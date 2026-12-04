//! Regression tests for the collection-schema validation gaps reported by the
//! 3,527-definition differential fuzz (`REPORT_CURATED.md` families 1–8).

use ferrobase_schema::{
    Collection, CollectionType, Field, ValidationError, check_collection_bind_types,
    check_collection_type_bind,
};
use serde_json::json;

fn error_of<'a>(errors: &'a [ValidationError], path: &str, code: &str) -> &'a ValidationError {
    errors
        .iter()
        .find(|error| error.path == path && error.code == code)
        .unwrap_or_else(|| {
            panic!("missing {path}/{code} in {errors:#?}");
        })
}

#[test]
fn duplicate_index_definitions_are_rejected() {
    let mut collection = Collection::new_base("rp_idx");
    collection.indexes = vec![
        "CREATE INDEX `i1` ON `rp_idx` (`id` COLLATE NOCASE)".to_owned(),
        "CREATE INDEX `i2` ON `rp_idx` (`id` COLLATE NOCASE)".to_owned(),
    ];
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(
        &errors,
        "indexes.1",
        "validation_duplicated_index_definition",
    );

    // A repeated index name is reported first (Go's `checkIndexes` returns on
    // the first problem).
    collection.indexes = vec![
        "CREATE INDEX `i1` ON `rp_idx` (`id`)".to_owned(),
        "CREATE INDEX `i1` ON `rp_idx` (`id`)".to_owned(),
    ];
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "indexes.1", "validation_duplicated_index_name");
    assert!(
        !errors
            .iter()
            .any(|error| error.code == "validation_duplicated_index_definition")
    );
}

#[test]
fn partial_index_without_predicate_is_invalid() {
    // Go's `indexRegex` requires `\s+where\s+<predicate>`, so a trailing WHERE
    // makes the whole expression invalid instead of being ignored.
    let mut collection = Collection::new_base("rp_where");
    collection.indexes = vec!["CREATE INDEX `i` ON `rp_where` (`id`) WHERE".to_owned()];
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "indexes.0", "validation_invalid_index_expression");

    // A real predicate is still accepted.
    collection.indexes = vec!["CREATE INDEX `i` ON `rp_where` (`id`) WHERE `id` != ''".to_owned()];
    collection.validate().expect("valid partial index");

    // Trailing garbage after the column list is invalid as well.
    collection.indexes = vec!["CREATE INDEX `i` ON `rp_where` (`id`) NOPE".to_owned()];
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "indexes.0", "validation_invalid_index_expression");

    // Go's regex accepts `WHERE` followed only by whitespace and normalizes the
    // empty predicate away when the expression is rebuilt.
    collection.indexes = vec!["CREATE INDEX `i` ON `rp_where` (`id`) WHERE   ".to_owned()];
    collection
        .validate()
        .expect("partial index with empty predicate");
    assert_eq!(
        ferrobase_schema::IndexExpr::parse(&collection.indexes[0]).build(),
        "CREATE INDEX `i` ON `rp_where` (`id`)"
    );
}

#[test]
fn update_immutability_errors_use_go_field_keys() {
    let original = Collection::new_base("immutable");
    let mut updated = original.clone();
    updated.collection_type = CollectionType::Auth;

    let errors = updated
        .validate_update(&original)
        .unwrap_err()
        .validation_errors();
    error_of(&errors, "type", "validation_collection_type_change");
}

#[test]
fn system_collection_rename_and_system_flag_use_go_field_keys() {
    let mut original = Collection::new_base("sys");
    original.system = true;
    let mut renamed = original.clone();
    renamed.name = "sys2".to_owned();
    let errors = renamed
        .validate_update(&original)
        .unwrap_err()
        .validation_errors();
    error_of(&errors, "name", "validation_collection_system_name_change");

    let mut flagged = original.clone();
    flagged.system = false;
    let errors = flagged
        .validate_update(&original)
        .unwrap_err()
        .validation_errors();
    error_of(
        &errors,
        "system",
        "validation_collection_system_flag_change",
    );
}

#[test]
fn view_indexes_error_is_keyed_by_indexes() {
    let mut view = Collection::new_view("view_idx");
    view.options = ferrobase_schema::CollectionOptions::View(ferrobase_schema::ViewOptions {
        view_query: "SELECT id FROM base".to_owned(),
        ..Default::default()
    });
    view.indexes = vec!["CREATE INDEX `i` ON `view_idx` (`id`)".to_owned()];
    let errors = view.validate().unwrap_err().validation_errors();
    error_of(&errors, "indexes", "validation_indexes_not_supported");
}

#[test]
fn null_relation_collection_id_is_required_like_go() {
    // `encoding/json` decodes an explicit null into the Go zero value, so the
    // typed accessors must not fail with `validation_invalid_options`.
    let field: Field =
        serde_json::from_value(json!({"name": "r", "type": "relation", "collectionId": null}))
            .expect("field");
    assert_eq!(field.as_relation().unwrap().collection_id, "");

    let mut collection = Collection::new_base("null_rel");
    collection.add_field(field);
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "fields.1.collectionId", "validation_required");
}

#[test]
fn bind_checks_match_go_decode_errors() {
    // The create/update handlers only need the rejection, but the import
    // handler embeds the message, so keep the wording pinned.
    let error = check_collection_bind_types(&json!({
        "name": "bind_parity",
        "type": "base",
        "fields": [{"name": "f", "type": "file", "maxSelect": "2"}]
    }))
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "json: cannot unmarshal JSON object into Go core.fieldWithType within \"/fields/0\": \
         failed to unmarshal field: json: cannot unmarshal JSON string into Go int within \"/maxSelect\""
    );

    let error = check_collection_type_bind(&json!({"name": 5, "type": "base"})).unwrap_err();
    assert_eq!(
        error.to_string(),
        "json: cannot unmarshal JSON number into Go string within \"/name\""
    );
}

#[test]
fn ozzo_empty_values_skip_min_rules() {
    // Go's `Min`/`Max` rules ignore zero values, so a text field may set
    // `min` without `max` and a password field may keep the default `min`.
    let mut text = Collection::new_base("zero_text");
    text.add_field(
        serde_json::from_value(json!({"name": "t", "type": "text", "min": 5})).expect("field"),
    );
    text.validate().expect("text min without max");

    let mut password = Collection::new_base("zero_pass");
    password.add_field(
        serde_json::from_value(json!({"name": "p", "type": "password", "min": 0})).expect("field"),
    );
    password.validate().expect("password min 0");

    let mut relation = Collection::new_base("zero_rel");
    relation.add_field(Field::relation("r", "pbc_1", 1));
    relation.validate().expect("relation maxSelect default");
}

#[test]
fn number_min_constraint_reports_go_params() {
    let mut collection = Collection::new_base("num_params");
    collection.add_field(
        serde_json::from_value(json!({"name": "n", "type": "number", "min": 3, "max": 0}))
            .expect("field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "fields.1.max", "validation_min_number_constraint");
    assert_eq!(error.params.get("min"), Some(&json!(3)), "{error:?}");
    assert_eq!(error.message, "Must be greater or equal than 3.");
}

#[test]
fn relation_max_select_requires_a_value_when_min_select_is_set() {
    let mut collection = Collection::new_base("rel_select");
    collection.add_field(Field::relation("r", "pbc_1", 1));
    collection.fields[1]
        .options
        .insert("minSelect".to_owned(), json!(3));
    collection.fields[1]
        .options
        .insert("maxSelect".to_owned(), json!(0));
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "fields.1.maxSelect", "validation_required");
}

#[test]
fn dual_domain_lists_report_empty_on_both_keys() {
    let mut collection = Collection::new_base("domains");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "e",
            "type": "email",
            "onlyDomains": ["a.com"],
            "exceptDomains": ["b.com"]
        }))
        .expect("field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let only = error_of(&errors, "fields.1.onlyDomains", "validation_empty");
    assert_eq!(only.message, "Must be blank.");
    let except = error_of(&errors, "fields.1.exceptDomains", "validation_empty");
    assert_eq!(except.message, "Must be blank.");
}

#[test]
fn date_options_are_normalized_like_go() {
    let mut collection = Collection::new_base("date_opts");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "d",
            "type": "date",
            "min": "2026-01-01",
            "max": "nope"
        }))
        .expect("field"),
    );
    collection.prepare_for_save();
    let options = collection.field("d").unwrap().as_date().unwrap();
    assert_eq!(options.min, "2026-01-01 00:00:00.000Z");
    assert_eq!(options.max, "");
    collection
        .validate()
        .expect("invalid date range is not rejected");
}

#[test]
fn autodate_drops_help_required_and_unknown_options() {
    let field: Field = serde_json::from_value(json!({
        "name": "d",
        "type": "autodate",
        "onCreate": true,
        "onUpdate": false,
        "required": true,
        "help": "x",
        "min": 100,
        "max": -5
    }))
    .expect("field");
    let mut collection = Collection::new_base("autodate_opts");
    collection.add_field(field);
    collection.prepare_for_save();
    let value = serde_json::to_value(collection.field("d").unwrap()).unwrap();
    assert_eq!(value["onCreate"], json!(true));
    assert_eq!(value["onUpdate"], json!(false));
    assert!(value.get("required").is_none(), "{value}");
    assert!(value.get("help").is_none(), "{value}");
    assert!(value.get("min").is_none(), "{value}");
    assert!(value.get("max").is_none(), "{value}");
}

#[test]
fn length_errors_use_go_out_of_range_code_and_params() {
    // collection name
    let collection = Collection::new_base("a".repeat(256));
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "name", "validation_length_out_of_range");
    assert_eq!(error.params.get("min"), Some(&json!(1)));
    assert_eq!(error.params.get("max"), Some(&json!(255)));

    // field help
    let mut collection = Collection::new_base("help_len");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "b",
            "type": "bool",
            "help": "h".repeat(301)
        }))
        .expect("field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "fields.1.help", "validation_length_out_of_range");
    assert_eq!(error.params.get("max"), Some(&json!(300)));
}

#[test]
fn reserved_field_names_use_not_in_message() {
    let mut collection = Collection::new_base("reserved_name");
    collection.add_field(
        serde_json::from_value(json!({"name": "collectionId", "type": "text"})).expect("field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "fields.1.name", "validation_not_in_invalid");
    assert_eq!(error.message, "Must not be in list.");
}

#[test]
fn invalid_regex_reports_go_error_text() {
    let mut collection = Collection::new_base("regex_bad");
    collection.add_field(
        serde_json::from_value(json!({"name": "t", "type": "text", "pattern": "["}))
            .expect("field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "fields.1.pattern", "validation_invalid_regex");
    assert_eq!(
        error.message,
        "Error parsing regexp: missing closing ]: `[`."
    );

    let mut collection = Collection::new_base("regex_group");
    collection.add_field(
        serde_json::from_value(json!({"name": "t", "type": "text", "pattern": "(abc"}))
            .expect("field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "fields.1.pattern", "validation_invalid_regex");
    assert_eq!(
        error.message,
        "Error parsing regexp: missing closing ): `(abc`."
    );
}

#[test]
fn view_write_rules_only_report_nil() {
    let mut view = Collection::new_view("view_rule");
    view.options = ferrobase_schema::CollectionOptions::View(ferrobase_schema::ViewOptions {
        view_query: "SELECT id FROM base".to_owned(),
        ..Default::default()
    });
    view.update_rule = Some("id != ''".to_owned());
    let errors = view.validate().unwrap_err().validation_errors();
    error_of(&errors, "updateRule", "validation_nil");
    assert!(
        !errors
            .iter()
            .any(|error| error.code == "validation_invalid_rule"),
        "{errors:#?}"
    );
}

#[test]
fn unknown_type_reports_in_invalid_only_on_update() {
    let original = Collection::new_base("bogus_type");
    let mut updated = original.clone();
    updated.collection_type = CollectionType::Other("bogus".to_owned());
    let errors = updated
        .validate_update(&original)
        .unwrap_err()
        .validation_errors();
    error_of(&errors, "type", "validation_in_invalid");
    assert!(
        !errors
            .iter()
            .any(|error| error.code == "validation_collection_type_change"),
        "{errors:#?}"
    );
}

#[test]
fn reserved_auth_field_name_suppresses_field_settings_errors() {
    let mut collection = Collection::new_auth("reserved_short_circuit");
    // A bad relation setting would normally be reported, but Go's staged
    // `Fields` validation stops at the reserved-name rule first.
    collection.add_field(
        serde_json::from_value(json!({
            "name": "rel",
            "type": "relation",
            "collectionId": "missing1234567",
            "minSelect": 5,
            "maxSelect": 1
        }))
        .expect("field"),
    );
    collection.add_field(
        serde_json::from_value(json!({"name": "oldPassword", "type": "text"})).expect("field"),
    );
    assert!(
        collection.fields.iter().any(|field| field.name == "rel"),
        "relation field was not added: {:?}",
        collection
            .fields
            .iter()
            .map(|field| &field.name)
            .collect::<Vec<_>>()
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    assert!(
        errors
            .iter()
            .any(|error| error.code == "validation_reserved_field_name"),
        "{errors:#?}"
    );
    assert!(
        !errors.iter().any(|error| error.path.contains("maxSelect")),
        "{errors:#?}"
    );
}

#[test]
fn importing_auth_over_base_keeps_zeroed_option_defaults() {
    let base = Collection::new_base("import_zero_options");
    let mut value = base.to_db_value();
    value["type"] = json!("auth");
    let collection = Collection::from_api_value_without_defaults(value).expect("collection");
    let auth = collection.auth_options().expect("auth options");
    assert!(auth.auth_token.secret.is_empty());
    assert_eq!(auth.auth_token.duration, 0);
    assert_eq!(auth.otp.duration, 0);

    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "options.authToken.secret", "validation_required");
    error_of(
        &errors,
        "options.otp.emailTemplate.subject",
        "validation_required",
    );

    // Factory defaults still apply for brand new imports.
    let fresh = Collection::from_api_value(json!({"name": "fresh_auth", "type": "auth"}))
        .expect("collection");
    let fresh = fresh.auth_options().expect("auth options");
    assert!(!fresh.auth_token.secret.is_empty());
}

#[test]
fn option_keys_of_other_field_types_are_dropped() {
    // Go decodes into typed structs, so cross-type options never round-trip.
    let mut collection = Collection::new_base("cross_type_options");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "s",
            "type": "select",
            "values": ["a"],
            "min": 100,
            "max": -5
        }))
        .expect("field"),
    );
    collection.add_field(
        serde_json::from_value(json!({
            "name": "d",
            "type": "date",
            "pattern": "[",
            "min": "",
            "max": ""
        }))
        .expect("field"),
    );
    let api = collection.to_api_value();
    assert!(api["fields"][1].get("min").is_none(), "{api}");
    assert!(api["fields"][1].get("max").is_none(), "{api}");
    assert!(api["fields"][2].get("pattern").is_none(), "{api}");

    // A base collection has no options: a stray viewQuery is dropped.
    let base = Collection::from_api_value(json!({
        "name": "base_view_query",
        "type": "base",
        "viewQuery": "SELECT id FROM x"
    }))
    .expect("collection");
    assert!(base.to_api_value().get("viewQuery").is_none());
}

/// The 32 provider factories registered by PocketBase v0.42.3's `tools/auth`
/// (`auth.Providers`). The schema must keep accepting all of them without
/// hardcoding the list as an allow-list.
const BUILTIN_PROVIDER_NAMES: [&str; 32] = [
    "apple",
    "bitbucket",
    "box",
    "discord",
    "facebook",
    "gitea",
    "gitee",
    "github",
    "gitlab",
    "google",
    "instagram2",
    "kakao",
    "lark",
    "linear",
    "livechat",
    "mailcow",
    "microsoft",
    "monday",
    "notion",
    "oidc",
    "oidc2",
    "oidc3",
    "patreon",
    "planningcenter",
    "spotify",
    "strava",
    "trakt",
    "twitch",
    "twitter",
    "vk",
    "wakatime",
    "yandex",
];

fn provider_config(name: &str) -> ferrobase_schema::OAuth2ProviderConfig {
    ferrobase_schema::OAuth2ProviderConfig {
        name: name.to_owned(),
        client_id: "client-id".to_owned(),
        client_secret: "client-secret".to_owned(),
        ..Default::default()
    }
}

#[test]
fn oauth2_provider_names_are_format_checked_not_allow_listed() {
    // The provider kind is resolved at runtime through `auth.Providers`, so a
    // custom name (`telegram` here, registered by a plugin in real apps) must
    // be a valid collection entry even though no built-in factory matches.
    let mut collection = Collection::new_auth("oauth2_custom_provider");
    let auth = collection.auth_options_mut().expect("auth");
    auth.oauth2.enabled = true;
    auth.oauth2.providers = Some(vec![provider_config("telegram")]);
    collection.validate().expect("custom provider name");

    // Every built-in provider name still validates, and so does the hyphen
    // form that used to be rejected by the allow-list.
    for name in BUILTIN_PROVIDER_NAMES.into_iter().chain(["bogus-provider"]) {
        let mut collection = Collection::new_auth("oauth2_builtin_provider");
        let auth = collection.auth_options_mut().expect("auth");
        auth.oauth2.enabled = true;
        auth.oauth2.providers = Some(vec![provider_config(name)]);
        collection
            .validate()
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
    }

    // Malformed identifiers keep PocketBase's missing-provider envelope.
    for name in ["Telegram", "telegram bot", "telegram!", "télegram"] {
        let mut collection = Collection::new_auth("oauth2_bad_name");
        let auth = collection.auth_options_mut().expect("auth");
        auth.oauth2.enabled = true;
        auth.oauth2.providers = Some(vec![provider_config(name)]);
        let errors = collection.validate().unwrap_err().validation_errors();
        let error = error_of(
            &errors,
            "options.oauth2.providers.0.name",
            "validation_missing_provider",
        );
        assert_eq!(error.params.get("name"), Some(&json!(name)));
    }
}

#[test]
fn oauth2_provider_fields_are_still_required() {
    let mut collection = Collection::new_auth("oauth2_bad_provider");
    let auth = collection.auth_options_mut().expect("auth");
    auth.oauth2.enabled = true;
    auth.oauth2.providers = Some(vec![ferrobase_schema::OAuth2ProviderConfig {
        name: "Bogus Provider".to_owned(),
        ..Default::default()
    }]);
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(
        &errors,
        "options.oauth2.providers.0.name",
        "validation_missing_provider",
    );
    error_of(
        &errors,
        "options.oauth2.providers.0.clientId",
        "validation_required",
    );
    error_of(
        &errors,
        "options.oauth2.providers.0.clientSecret",
        "validation_required",
    );

    // An empty name is required, not merely malformed.
    let mut collection = Collection::new_auth("oauth2_empty_provider");
    let auth = collection.auth_options_mut().expect("auth");
    auth.oauth2.enabled = true;
    auth.oauth2.providers = Some(vec![ferrobase_schema::OAuth2ProviderConfig {
        client_id: "client-id".to_owned(),
        client_secret: "client-secret".to_owned(),
        ..Default::default()
    }]);
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(
        &errors,
        "options.oauth2.providers.0.name",
        "validation_required",
    );
}

#[test]
fn identity_field_errors_are_array_level_and_gated() {
    let mut collection = Collection::new_auth("identity_fields");
    collection
        .auth_options_mut()
        .expect("auth")
        .password_auth
        .identity_fields = vec!["missing_field".to_owned()];
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(
        &errors,
        "options.passwordAuth.identityFields",
        "validation_missing_field",
    );
    assert_eq!(error.params.get("fieldName"), Some(&json!("missing_field")));

    // Any failing auth option short-circuits the identity-field check.
    let mut collection = Collection::new_auth("identity_fields_gated");
    let auth = collection.auth_options_mut().expect("auth");
    auth.password_auth.identity_fields = vec!["missing_field".to_owned()];
    auth.oauth2.enabled = true;
    auth.oauth2.providers = Some(vec![ferrobase_schema::OAuth2ProviderConfig {
        name: "bogus-provider".to_owned(),
        ..Default::default()
    }]);
    let errors = collection.validate().unwrap_err().validation_errors();
    assert!(
        !errors
            .iter()
            .any(|error| error.path.contains("identityFields")),
        "{errors:#?}"
    );
}

#[test]
fn index_with_empty_table_name_is_still_valid() {
    let mut collection = Collection::new_base("empty_index_table");
    collection.indexes = vec!["CREATE INDEX i ON `` (`id`)".to_owned()];
    collection
        .validate()
        .expect("an index with an empty table name is valid in Go");
}

#[test]
fn view_with_bad_index_reports_only_the_not_supported_error() {
    // Go's `checkIndexes` returns `validation_indexes_not_supported` before it
    // parses a single expression, so a view with an unparsable index must not
    // also report `indexes.0`.
    let mut view = Collection::new_view("view_bad_idx");
    view.options = ferrobase_schema::CollectionOptions::View(ferrobase_schema::ViewOptions {
        view_query: "SELECT id FROM base".to_owned(),
        ..Default::default()
    });
    view.indexes = vec![
        "not a valid index".to_owned(),
        "CREATE INDEX `dup` ON `view_bad_idx` (`id`)".to_owned(),
        "CREATE INDEX `dup` ON `view_bad_idx` (`id`)".to_owned(),
    ];
    let errors = view.validate().unwrap_err().validation_errors();
    error_of(&errors, "indexes", "validation_indexes_not_supported");
    assert_eq!(errors.len(), 1, "{errors:#?}");
}

#[test]
fn file_thumbs_use_go_not_in_then_match_codes() {
    // Go validates `Each(NotIn("0x0","0x0t","0x0b","0x0f"), Match(ThumbSizeRegex))`.
    let mut collection = Collection::new_base("thumb_codes");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "f",
            "type": "file",
            "thumbs": ["0x0", "bad", "100x0t", "0x0f"]
        }))
        .expect("file field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let reserved = error_of(&errors, "fields.1.thumbs.0", "validation_not_in_invalid");
    assert_eq!(reserved.message, "Must not be in list.");
    let malformed = error_of(&errors, "fields.1.thumbs.1", "validation_match_invalid");
    assert_eq!(malformed.message, "Must be in a valid format.");
    // "100x0t" is a valid thumb, "0x0f" hits the blacklist.
    assert!(!errors.iter().any(|error| error.path == "fields.1.thumbs.2"));
    error_of(&errors, "fields.1.thumbs.3", "validation_not_in_invalid");
}

#[test]
fn domain_lists_use_go_is_domain_code() {
    let mut collection = Collection::new_base("domain_codes");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "email",
            "type": "email",
            "exceptDomains": ["ok.com", "not a domain"]
        }))
        .expect("email field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    let error = error_of(&errors, "fields.1.exceptDomains.1", "validation_is_domain");
    assert_eq!(error.message, "Must be a valid domain.");

    let mut collection = Collection::new_base("domain_codes_only");
    collection.add_field(
        serde_json::from_value(json!({
            "name": "url",
            "type": "url",
            "onlyDomains": ["bad_domain"]
        }))
        .expect("url field"),
    );
    let errors = collection.validate().unwrap_err().validation_errors();
    error_of(&errors, "fields.1.onlyDomains.0", "validation_is_domain");
}

#[test]
fn unknown_type_create_keeps_the_base_scaffold_without_fields() {
    // Go's `NewCollection` has no unknown-type branch and falls back to the
    // base factory, so an omitted `fields` key keeps the `id` field.
    let collection =
        Collection::from_api_value(json!({"name": "unknown_no_fields", "type": "bogus"}))
            .expect("collection");
    assert!(matches!(collection.collection_type, CollectionType::Other(ref t) if t == "bogus"));
    assert_eq!(collection.fields.len(), 1, "{:#?}", collection.fields);
    assert_eq!(collection.fields[0].name, "id");

    // An explicit `fields` key (even null/[]) replaces the scaffold.
    for fields in [json!([]), json!(null)] {
        let collection = Collection::from_api_value(
            json!({"name": "unknown_with_fields", "type": "bogus", "fields": fields}),
        )
        .expect("collection");
        assert!(collection.fields.is_empty(), "{:#?}", collection.fields);
    }
}
