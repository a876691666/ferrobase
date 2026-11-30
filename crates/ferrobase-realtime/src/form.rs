//! `POST /api/realtime` subscription form and its validation.
//!
//! Reproduces `realtimeSubscribeForm.validate` from `apis/realtime.go`:
//!
//! ```go
//! validation.Field(&form.ClientId, validation.Required, validation.Length(1, 255)),
//! validation.Field(&form.Subscriptions,
//!     validation.Length(0, 1000),
//!     validation.Each(validation.Length(0, 2500)),
//! )
//! ```
//!
//! The request has to reference an existing realtime client id; the broker
//! lookup (`404 Missing or invalid client id.`) and the auth-transition rule
//! (`403`) are enforced by [`crate::broker::Broker::update_subscriptions`].

use serde::{Deserialize, Serialize};

use crate::error::ValidationError;

/// Maximum `clientId` length in **characters** (Go `validation.Length(1, 255)`
/// counts runes, not bytes).
pub const MAX_CLIENT_ID_LENGTH: usize = 255;

/// Maximum number of subscription entries (Go `validation.Length(0, 1000)`).
pub const MAX_SUBSCRIPTIONS: usize = 1_000;

/// Maximum length of a single subscription topic in **characters** (Go
/// `validation.Each(validation.Length(0, 2500))` counts runes, not bytes).
pub const MAX_SUBSCRIPTION_LENGTH: usize = 2_500;

/// Body of `POST /api/realtime`.
///
/// Both fields use PocketBase's camelCase wire names. Missing fields default to
/// empty, so a payload without `clientId` fails validation with
/// [`ValidationError::ClientIdRequired`], matching Go's zero-value binding.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SubscribeForm {
    /// Realtime client id returned by `PB_CONNECT`.
    pub client_id: String,

    /// Replacement subscription list (the request replaces, never appends).
    pub subscriptions: Vec<String>,
}

impl SubscribeForm {
    /// Creates a form from its parts.
    pub fn new(client_id: impl Into<String>, subscriptions: Vec<String>) -> Self {
        Self {
            client_id: client_id.into(),
            subscriptions,
        }
    }

    /// Parses a JSON request body.
    ///
    /// Mirrors Go's `BindBody` with `json.MatchCaseInsensitiveNames(true)`
    /// (`tools/router/event.go`): field names are matched case-insensitively
    /// and JSON `null` values fall back to the zero value, like unmarshaling
    /// `null` into a Go string/slice.
    pub fn from_json(body: &[u8]) -> Result<Self, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_slice(body)?;

        let serde_json::Value::Object(object) = value else {
            // A non-object payload is a decoding error in Go (`json.Unmarshal`
            // into a struct), and serde can otherwise accept a struct from a
            // positional sequence when all fields are defaulted. Deliberately
            // deserialize a value that can never be a struct to surface the
            // same "invalid type" error.
            return serde_json::from_value(serde_json::Value::Null);
        };

        let mut canonical = serde_json::Map::new();
        for name in ["clientId", "subscriptions"] {
            let Some((_, field)) = object
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            if field.is_null() {
                continue; // Go leaves the zero value untouched for null.
            }
            canonical.insert(name.to_owned(), field.clone());
        }

        serde_json::from_value(serde_json::Value::Object(canonical))
    }

    /// Builds a form from `application/x-www-form-urlencoded` or
    /// `multipart/form-data` field pairs (Go's `UnmarshalRequestData`).
    ///
    /// `clientId` is a single value; repeated `subscriptions` fields are
    /// collected in order, matching Go's `[]string` binding.
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut form = Self::default();

        for (name, value) in pairs {
            match name.as_str() {
                "clientId" => {
                    if form.client_id.is_empty() {
                        form.client_id = value.clone();
                    }
                }
                "subscriptions" => form.subscriptions.push(value.clone()),
                _ => {}
            }
        }

        form
    }

    /// Validates the form, returning the first error in field order
    /// (`clientId` first, then `subscriptions`), like Go's `ValidateStruct`.
    ///
    /// String lengths are measured in Unicode scalar values because Go's
    /// `validation.Length` uses `utf8.RuneCountInString`, not byte length.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.client_id.is_empty() {
            return Err(ValidationError::ClientIdRequired);
        }
        if self.client_id.chars().count() > MAX_CLIENT_ID_LENGTH {
            return Err(ValidationError::ClientIdTooLong {
                len: self.client_id.chars().count(),
            });
        }
        if self.subscriptions.len() > MAX_SUBSCRIPTIONS {
            return Err(ValidationError::TooManySubscriptions {
                len: self.subscriptions.len(),
            });
        }
        for (index, subscription) in self.subscriptions.iter().enumerate() {
            if subscription.chars().count() > MAX_SUBSCRIPTION_LENGTH {
                return Err(ValidationError::SubscriptionTooLong {
                    index,
                    len: subscription.chars().count(),
                });
            }
        }

        Ok(())
    }

    /// Consumes the form and returns it wrapped in [`ValidatedSubscribeForm`]
    /// after a successful [`SubscribeForm::validate`].
    pub fn into_validated(self) -> Result<ValidatedSubscribeForm, ValidationError> {
        self.validate()?;
        Ok(ValidatedSubscribeForm(self))
    }
}

/// A [`SubscribeForm`] that passed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSubscribeForm(SubscribeForm);

impl ValidatedSubscribeForm {
    /// The validated client id (non-empty, at most 255 characters).
    pub fn client_id(&self) -> &str {
        &self.0.client_id
    }

    /// The validated subscription list.
    pub fn subscriptions(&self) -> &[String] {
        &self.0.subscriptions
    }

    /// Splits the validated form into its parts.
    pub fn into_parts(self) -> (String, Vec<String>) {
        (self.0.client_id, self.0.subscriptions)
    }

    /// Borrows the underlying form.
    pub fn as_form(&self) -> &SubscribeForm {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(client_id: &str, subscriptions: Vec<String>) -> SubscribeForm {
        SubscribeForm::new(client_id, subscriptions)
    }

    #[test]
    fn accepts_valid_forms() {
        assert!(form("abc", vec![]).validate().is_ok());
        assert!(form("abc", vec!["users/1".to_owned()]).validate().is_ok());

        let max_client = "x".repeat(MAX_CLIENT_ID_LENGTH);
        let max_sub = "y".repeat(MAX_SUBSCRIPTION_LENGTH);
        let max_count: Vec<String> = (0..MAX_SUBSCRIPTIONS).map(|_| "t".to_owned()).collect();

        assert!(form(&max_client, vec![]).validate().is_ok());
        assert!(form("abc", vec![max_sub]).validate().is_ok());
        assert!(form("abc", max_count).validate().is_ok());
    }

    #[test]
    fn length_limits_count_characters_not_bytes() {
        // 255 CJK characters = 765 UTF-8 bytes: Go accepts this (runes).
        let multibyte_client = "用".repeat(MAX_CLIENT_ID_LENGTH);
        assert_eq!(multibyte_client.len(), MAX_CLIENT_ID_LENGTH * 3);
        assert!(form(&multibyte_client, vec![]).validate().is_ok());
        assert!(
            form(&multibyte_client.repeat(2), vec![])
                .validate()
                .is_err()
        );

        let multibyte_subscription = "题".repeat(MAX_SUBSCRIPTION_LENGTH);
        assert!(
            form("abc", vec![multibyte_subscription.clone()])
                .validate()
                .is_ok()
        );
        let error = form("abc", vec![multibyte_subscription + "题"])
            .validate()
            .expect_err("too long");
        assert_eq!(
            error,
            ValidationError::SubscriptionTooLong {
                index: 0,
                len: MAX_SUBSCRIPTION_LENGTH + 1
            }
        );
    }

    #[test]
    fn requires_client_id() {
        let error = form("", vec![]).validate().expect_err("empty clientId");

        assert_eq!(error, ValidationError::ClientIdRequired);
        assert_eq!(error.field(), "clientId");
        assert_eq!(error.code(), "validation_required");
        assert_eq!(error.index(), None);
        assert_eq!(error.status(), 400);
        assert_eq!(error.message(), "Cannot be blank.");
        assert_eq!(error.length_bounds(), None);
    }

    #[test]
    fn rejects_long_client_id() {
        let error = form(&"x".repeat(MAX_CLIENT_ID_LENGTH + 1), vec![])
            .validate()
            .expect_err("long clientId");

        assert_eq!(
            error,
            ValidationError::ClientIdTooLong {
                len: MAX_CLIENT_ID_LENGTH + 1
            }
        );
        assert_eq!(error.code(), "validation_length_out_of_range");
        assert_eq!(error.length_bounds(), Some((1, MAX_CLIENT_ID_LENGTH)));
        assert_eq!(error.message(), "The length must be between 1 and 255.");
    }

    #[test]
    fn rejects_too_many_subscriptions() {
        let subscriptions = vec!["t".to_owned(); MAX_SUBSCRIPTIONS + 1];
        let error = form("abc", subscriptions).validate().expect_err("too many");

        assert_eq!(error.field(), "subscriptions");
        assert_eq!(error.index(), None);
        assert_eq!(error.code(), "validation_length_too_long");
        assert_eq!(error.length_bounds(), Some((0, MAX_SUBSCRIPTIONS)));
        assert_eq!(error.message(), "The length must be no more than 1000.");
    }

    #[test]
    fn rejects_too_long_subscription_with_index() {
        let subscriptions = vec![
            "users/1".to_owned(),
            "z".repeat(MAX_SUBSCRIPTION_LENGTH + 1),
        ];
        let error = form("abc", subscriptions).validate().expect_err("too long");

        assert_eq!(
            error,
            ValidationError::SubscriptionTooLong {
                index: 1,
                len: MAX_SUBSCRIPTION_LENGTH + 1
            }
        );
        assert_eq!(error.field(), "subscriptions");
        assert_eq!(error.index(), Some(1));
        assert_eq!(error.code(), "validation_length_too_long");
        assert_eq!(error.length_bounds(), Some((0, MAX_SUBSCRIPTION_LENGTH)));
        assert_eq!(error.message(), "The length must be no more than 2500.");
    }

    #[test]
    fn deserializes_camel_case_and_missing_fields() {
        let parsed = SubscribeForm::from_json(br#"{"clientId":"abc","subscriptions":["users/1"]}"#)
            .expect("parse form");
        assert_eq!(parsed.client_id, "abc");
        assert_eq!(parsed.subscriptions, vec!["users/1".to_owned()]);

        let missing = SubscribeForm::from_json(br#"{"clientId":"abc"}"#).expect("parse form");
        assert!(missing.subscriptions.is_empty());

        let empty = SubscribeForm::from_json(b"{}").expect("parse form");
        assert_eq!(empty.validate(), Err(ValidationError::ClientIdRequired));
    }

    #[test]
    fn json_field_names_are_case_insensitive_like_go() {
        let parsed = SubscribeForm::from_json(br#"{"CLIENTID":"abc","Subscriptions":["users/1"]}"#)
            .expect("parse form");
        assert_eq!(parsed.client_id, "abc");
        assert_eq!(parsed.subscriptions, vec!["users/1".to_owned()]);

        // JSON null falls back to the Go zero value instead of failing.
        let nulls = SubscribeForm::from_json(br#"{"clientId":null,"subscriptions":null}"#)
            .expect("parse form");
        assert!(nulls.client_id.is_empty());
        assert!(nulls.subscriptions.is_empty());

        // Wrong types and non-object payloads stay decoding errors (400).
        assert!(SubscribeForm::from_json(br#"{"clientId":123}"#).is_err());
        assert!(SubscribeForm::from_json(br#"{"subscriptions":[1]}"#).is_err());
        assert!(SubscribeForm::from_json(b"[]").is_err());
        assert!(SubscribeForm::from_json(b"null").is_err());
    }

    #[test]
    fn form_pairs_bind_client_id_and_repeated_subscriptions() {
        let pairs = vec![
            ("clientId".to_owned(), "abc".to_owned()),
            ("subscriptions".to_owned(), "users/1".to_owned()),
            ("subscriptions".to_owned(), "posts/*".to_owned()),
            ("ignored".to_owned(), "x".to_owned()),
        ];

        let form = SubscribeForm::from_pairs(&pairs);
        assert_eq!(form.client_id, "abc");
        assert_eq!(form.subscriptions, ["users/1", "posts/*"]);

        let empty = SubscribeForm::from_pairs(&[]);
        assert_eq!(empty.validate(), Err(ValidationError::ClientIdRequired));
    }

    #[test]
    fn into_validated_exposes_invariants() {
        let validated = form("abc", vec!["users/1".to_owned()])
            .into_validated()
            .expect("valid");

        assert_eq!(validated.client_id(), "abc");
        assert_eq!(validated.subscriptions(), ["users/1".to_owned()]);
        assert_eq!(
            validated.as_form(),
            &form("abc", vec!["users/1".to_owned()])
        );

        let (client_id, subscriptions) = validated.into_parts();
        assert_eq!(client_id, "abc");
        assert_eq!(subscriptions.len(), 1);
    }
}
