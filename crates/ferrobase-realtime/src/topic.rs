//! Topic grammar and subscription matching.
//!
//! # Accepted topic forms
//!
//! PocketBase has no formal topic enum: a subscription is an opaque string and
//! the server matches it by **prefix**. The forms produced by the official SDK
//! and the server (`apis/realtime.go`) are:
//!
//! | Form | Meaning | Matching prefix |
//! |---|---|---|
//! | `<collection>/<recordId>` | one record | `<collection>/<recordId>?` |
//! | `<collection>/*` | all records of a collection (list rule) | `<collection>/*?` |
//! | `<collection>` | all records of a collection (deprecated alias) | `<collection>?` |
//! | `@oauth2` | OAuth2 "all in one" redirect result | `@oauth2?` |
//! | anything else | custom topic broadcast by the application | `<raw>?` |
//!
//! `<collection>` may be a **collection id** or a **collection name**; both are
//! always expanded by the API layer (see the six `subscriptionRuleMap` keys in
//! `realtimeBroadcastRecord`). Record-level and wildcard topics may carry
//! `?options={"query":...,"headers":...}` (see [`crate::options`]).
//!
//! # Matching rule
//!
//! Go builds the prefix set as `<collection>/<record>?`, `<collection>/*?` and
//! `<collection>?` and then calls `client.Subscriptions(prefix)`, which tests
//! `strings.HasPrefix(subscription+"?", prefix)`. The trailing `?` is what
//! makes the bare form (`users/rec1`, no options) match the `users/rec1?`
//! prefix while keeping `users/rec1` distinct from `users/rec10`.
//! [`subscription_matches_prefix`] reproduces that rule exactly.
//!
//! Note that a subscription key is the **full raw string**, including its
//! query string. That is why the event name of a broadcast is the raw
//! subscription and not the bare topic.

use crate::message::OAUTH2_TOPIC;
use crate::options::{SubscriptionOptions, options_from_subscription};

/// Wildcard record segment (`<collection>/*`).
pub const WILDCARD: &str = "*";

/// Classification of a topic string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TopicKind {
    /// `<collection>/<recordId>`.
    Record,
    /// `<collection>/*`.
    RecordWildcard,
    /// `<collection>` (deprecated wildcard alias) or a custom single-segment
    /// topic.
    CollectionWildcard,
    /// `@oauth2`.
    OAuth2,
    /// Any other, non-standard topic (for example `a/b/c`).
    Custom,
}

impl TopicKind {
    /// Stable lowercase name, useful for logging and tests.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Record => "record",
            Self::RecordWildcard => "record_wildcard",
            Self::CollectionWildcard => "collection_wildcard",
            Self::OAuth2 => "oauth2",
            Self::Custom => "custom",
        }
    }
}

/// A parsed subscription topic.
///
/// Parsing never fails: PocketBase accepts arbitrary subscription strings, so
/// unknown shapes become [`TopicKind::Custom`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topic {
    raw: String,
    path: String,
    collection: Option<String>,
    record_id: Option<String>,
    kind: TopicKind,
    options: SubscriptionOptions,
}

impl Topic {
    /// Parses a raw subscription/topic string.
    pub fn parse(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let options = options_from_subscription(&raw);

        let raw_path = raw.split_once('?').map_or(raw.as_str(), |(path, _)| path);
        let path = raw_path
            .split_once('#')
            .map_or(raw_path, |(path, _)| path)
            .to_owned();

        if path == OAUTH2_TOPIC {
            return Self {
                raw,
                path,
                collection: None,
                record_id: None,
                kind: TopicKind::OAuth2,
                options,
            };
        }

        if let Some((collection, target)) = path.split_once('/') {
            let collection = collection.to_owned();
            let target = target.to_owned();

            if target == WILDCARD {
                return Self {
                    raw,
                    path,
                    collection: Some(collection),
                    record_id: None,
                    kind: TopicKind::RecordWildcard,
                    options,
                };
            }

            if target.is_empty() || target.contains('/') {
                return Self {
                    raw,
                    path,
                    collection: None,
                    record_id: None,
                    kind: TopicKind::Custom,
                    options,
                };
            }

            return Self {
                raw,
                path,
                collection: Some(collection),
                record_id: Some(target),
                kind: TopicKind::Record,
                options,
            };
        }

        if path.is_empty() || path.starts_with('@') {
            return Self {
                raw,
                path,
                collection: None,
                record_id: None,
                kind: TopicKind::Custom,
                options,
            };
        }

        Self {
            raw,
            path: path.clone(),
            collection: Some(path),
            record_id: None,
            kind: TopicKind::CollectionWildcard,
            options,
        }
    }

    /// Builds the `@oauth2` topic.
    pub fn oauth2() -> Self {
        Self::parse(OAUTH2_TOPIC)
    }

    /// Builds a `<collection>/<recordId>` topic.
    pub fn record(collection: impl Into<String>, record_id: impl Into<String>) -> Self {
        Self::parse(format!("{}/{}", collection.into(), record_id.into()))
    }

    /// Builds a `<collection>/*` topic.
    pub fn record_wildcard(collection: impl Into<String>) -> Self {
        Self::parse(format!("{}/{WILDCARD}", collection.into()))
    }

    /// Builds a `<collection>` topic (deprecated wildcard alias).
    pub fn collection_wide(collection: impl Into<String>) -> Self {
        Self::parse(collection.into())
    }

    /// Builds a custom topic.
    pub fn custom(raw: impl Into<String>) -> Self {
        Self::parse(raw.into())
    }

    /// The exact string the client submitted (including `?options=...`).
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Topic path without query string or fragment, as accepted by the broker.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Topic classification.
    pub fn kind(&self) -> TopicKind {
        self.kind
    }

    /// Collection id or name, when the topic addresses a collection.
    pub fn collection(&self) -> Option<&str> {
        self.collection.as_deref()
    }

    /// Record id for [`TopicKind::Record`] topics.
    ///
    /// Returns `None` for wildcard, OAuth2 and custom topics.
    pub fn record_id(&self) -> Option<&str> {
        self.record_id.as_deref()
    }

    /// Request options parsed from the raw query string.
    pub fn options(&self) -> &SubscriptionOptions {
        &self.options
    }

    /// Returns `true` for the `@oauth2` topic.
    pub fn is_oauth2(&self) -> bool {
        self.kind == TopicKind::OAuth2
    }

    /// Returns `true` for `<collection>/*`.
    pub fn is_wildcard(&self) -> bool {
        self.kind == TopicKind::RecordWildcard
    }

    /// The prefix used to match client subscriptions for a broadcast.
    ///
    /// The trailing `?` is required by PocketBase's matching rule (see the
    /// [module docs](self)); the OAuth2 topic uses `@oauth2?` so that it only
    /// matches the bare topic and its options-carrying variants.
    pub fn prefix(&self) -> String {
        match self.kind {
            TopicKind::OAuth2 => format!("{OAUTH2_TOPIC}?"),
            TopicKind::Record => format!(
                "{}/{}?",
                self.collection.as_deref().unwrap_or_default(),
                self.record_id.as_deref().unwrap_or_default()
            ),
            TopicKind::RecordWildcard => format!(
                "{}/{WILDCARD}?",
                self.collection.as_deref().unwrap_or_default()
            ),
            TopicKind::CollectionWildcard | TopicKind::Custom => format!("{}?", self.path),
        }
    }

    /// Returns `true` when `subscription` (a raw client subscription) would
    /// receive this topic's broadcasts.
    pub fn matches_subscription(&self, subscription: &str) -> bool {
        subscription_matches_prefix(subscription, &self.prefix())
    }
}

/// Reproduces Go's `strings.HasPrefix(subscription+"?", prefix)` rule.
///
/// `subscription` is the raw client subscription (possibly with options);
/// `prefix` is one of the prefixes returned by [`Topic::prefix`] or by the
/// helpers below.
pub fn subscription_matches_prefix(subscription: &str, prefix: &str) -> bool {
    if subscription.starts_with(prefix) {
        return true;
    }

    let subscription_bytes = subscription.as_bytes();
    let prefix_bytes = prefix.as_bytes();

    prefix_bytes.len() == subscription_bytes.len() + 1
        && prefix_bytes[..subscription_bytes.len()] == *subscription_bytes
        && prefix_bytes[subscription_bytes.len()] == b'?'
}

/// Prefix matching all subscriptions of a single record.
pub fn record_topic_prefix(collection: &str, record_id: &str) -> String {
    format!("{collection}/{record_id}?")
}

/// Prefix matching the `<collection>/*` wildcard subscriptions.
pub fn record_wildcard_topic_prefix(collection: &str) -> String {
    format!("{collection}/{WILDCARD}?")
}

/// Prefix matching the deprecated `<collection>` wildcard subscriptions.
pub fn collection_topic_prefix(collection: &str) -> String {
    format!("{collection}?")
}

/// Prefix matching the `@oauth2` subscription.
pub fn oauth2_topic_prefix() -> &'static str {
    "@oauth2?"
}

/// All record-related prefixes PocketBase registers for one record broadcast.
///
/// Mirrors `subscriptionRuleMap` from `realtimeBroadcastRecord`, expanded for
/// both the collection id and the collection name:
///
/// ```text
/// <name>/<recordId>?   <id>/<recordId>?
/// <name>/*?            <id>/*?
/// <name>?              <id>?          (deprecated)
/// ```
///
/// The access rule to apply for each prefix is the API layer's concern
/// (`viewRule` for record prefixes, `listRule` for wildcard prefixes).
pub fn record_broadcast_prefixes(
    collection_id: &str,
    collection_name: &str,
    record_id: &str,
) -> Vec<String> {
    let mut prefixes = vec![
        record_topic_prefix(collection_name, record_id),
        record_topic_prefix(collection_id, record_id),
        record_wildcard_topic_prefix(collection_name),
        record_wildcard_topic_prefix(collection_id),
        collection_topic_prefix(collection_name),
        collection_topic_prefix(collection_id),
    ];

    // Go stores these keys in a map, so an id equal to the name collapses to
    // three unique prefixes instead of delivering every message twice.
    let mut seen = std::collections::HashSet::new();
    prefixes.retain(|prefix| seen.insert(prefix.clone()));

    prefixes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_record_topic() {
        let topic = Topic::parse("users/rec123");

        assert_eq!(topic.kind(), TopicKind::Record);
        assert_eq!(topic.collection(), Some("users"));
        assert_eq!(topic.record_id(), Some("rec123"));
        assert_eq!(topic.path(), "users/rec123");
        assert_eq!(topic.prefix(), "users/rec123?");
        assert!(!topic.is_wildcard());
    }

    #[test]
    fn parses_wildcard_collection_and_oauth2_topics() {
        let wildcard = Topic::parse("users/*");
        assert_eq!(wildcard.kind(), TopicKind::RecordWildcard);
        assert_eq!(wildcard.prefix(), "users/*?");
        assert!(wildcard.is_wildcard());

        let collection = Topic::parse("users");
        assert_eq!(collection.kind(), TopicKind::CollectionWildcard);
        assert_eq!(collection.prefix(), "users?");

        let oauth2 = Topic::oauth2();
        assert!(oauth2.is_oauth2());
        assert_eq!(oauth2.prefix(), "@oauth2?");
    }

    #[test]
    fn parses_options_and_fragments() {
        let topic = Topic::parse(r#"users/rec1?options={"query":{"filter":"a=b"}}"#);

        assert_eq!(topic.kind(), TopicKind::Record);
        assert_eq!(topic.path(), "users/rec1");
        assert_eq!(
            topic.raw(),
            r#"users/rec1?options={"query":{"filter":"a=b"}}"#
        );
        assert_eq!(
            topic.options().query.get("filter").map(String::as_str),
            Some("a=b")
        );
        assert_eq!(topic.prefix(), "users/rec1?");

        assert_eq!(Topic::parse("users/rec1#frag").path(), "users/rec1");
    }

    #[test]
    fn constructors_build_the_expected_topics() {
        let record = Topic::record("col", "rec");
        assert_eq!(
            (record.kind(), record.prefix().as_str()),
            (TopicKind::Record, "col/rec?")
        );

        let wildcard = Topic::record_wildcard("col");
        assert_eq!(
            (wildcard.kind(), wildcard.prefix().as_str()),
            (TopicKind::RecordWildcard, "col/*?")
        );

        let wide = Topic::collection_wide("col");
        assert_eq!(
            (wide.kind(), wide.prefix().as_str()),
            (TopicKind::CollectionWildcard, "col?")
        );

        // A single slash is always parsed as a record topic; custom topics
        // with more segments stay opaque.
        let custom = Topic::custom("build/finished/extra");
        assert_eq!(custom.kind(), TopicKind::Custom);
        assert_eq!(custom.prefix(), "build/finished/extra?");
    }

    #[test]
    fn unknown_shapes_are_custom() {
        assert_eq!(Topic::parse("a/b/c").kind(), TopicKind::Custom);
        assert_eq!(Topic::parse("").kind(), TopicKind::Custom);
        assert_eq!(Topic::parse("@custom").kind(), TopicKind::Custom);
        assert_eq!(Topic::parse("a/b/c").prefix(), "a/b/c?");
    }

    #[test]
    fn prefix_matching_matches_go() {
        // Go: subscription "sub1" matches prefixes "sub1" and "sub1?", and
        // also the broader "sub".
        assert!(subscription_matches_prefix("sub1", "sub1"));
        assert!(subscription_matches_prefix("sub1", "sub1?"));
        assert!(subscription_matches_prefix("sub11", "sub1"));
        assert!(subscription_matches_prefix("sub1", "sub"));
        assert!(!subscription_matches_prefix("sub2", "sub1?"));

        // Options variants still match the bare prefix.
        assert!(subscription_matches_prefix(
            r#"users/1?options={"query":{}}"#,
            "users/1?"
        ));

        // The trailing "?" prevents users/1 from matching users/10.
        assert!(!subscription_matches_prefix("users/10", "users/1?"));
    }

    #[test]
    fn topic_matches_only_its_own_subscriptions() {
        let record = Topic::parse("users/1");

        assert!(record.matches_subscription("users/1"));
        assert!(record.matches_subscription(r#"users/1?options={"query":{}}"#));
        assert!(!record.matches_subscription("users/10"));
        assert!(!record.matches_subscription("users/*"));
        assert!(!record.matches_subscription("posts/1"));

        let oauth2 = Topic::oauth2();
        assert!(oauth2.matches_subscription("@oauth2"));
        assert!(!oauth2.matches_subscription("@oauth2-extra"));
    }

    #[test]
    fn record_broadcast_prefixes_cover_id_and_name() {
        let prefixes = record_broadcast_prefixes("col_id", "users", "rec1");

        assert_eq!(
            prefixes,
            vec![
                "users/rec1?".to_owned(),
                "col_id/rec1?".to_owned(),
                "users/*?".to_owned(),
                "col_id/*?".to_owned(),
                "users?".to_owned(),
                "col_id?".to_owned(),
            ]
        );
        assert_eq!(oauth2_topic_prefix(), "@oauth2?");

        // Map-key semantics: identical ids/names collapse to three prefixes.
        assert_eq!(record_broadcast_prefixes("users", "users", "rec1").len(), 3);
    }
}
