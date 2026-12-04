//! Runtime registry of OAuth2 provider factories.
//!
//! PocketBase keeps every OAuth2 provider in a package-level map,
//! `auth.Providers map[string]ProviderFactoryFunc` (`tools/auth/auth.go:19`),
//! and looks a provider up by name through `auth.NewProviderByName`
//! (`tools/auth/auth.go:23`). Plugins register their own provider by assigning
//! into that map before the app bootstraps:
//!
//! ```go
//! auth.Providers["telegram"] = func() auth.Provider { return &telegramProvider{} }
//! ```
//!
//! [`AuthProviders`] is the same registry for Ferrobase. [`PROVIDERS`] (the
//! static upstream table) is the built-in half of it: a registered entry takes
//! precedence over a built-in provider with the same name, exactly like
//! assigning into the Go map replaces the factory used by
//! `NewProviderByName`. A collection's `oauth2.providers` entry is still what
//! enables a provider for that collection and supplies its client id/secret;
//! the registry only supplies the provider kind (endpoints, scopes, PKCE
//! defaults).
//!
//! # Global state
//!
//! The registry is process-global, like PocketBase's map: a plugin registers
//! once at startup, before serving. Tests that register a name must
//! [`AuthProviders::unregister`] it afterwards (or use [`AuthProviders::clear`])
//! so parallel tests in the same process do not observe each other's entries.
//!
//! [`PROVIDERS`]: crate::oauth2::PROVIDERS

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use crate::oauth2::{self, OAuth2Provider};

/// Factory for a fresh provider template (`auth.ProviderFactoryFunc`).
///
/// A factory (rather than a shared instance) is what PocketBase stores, so a
/// caller that materializes a provider from the collection config always gets
/// its own copy and per-request overrides (redirect URL, context, ...) never
/// leak between requests.
pub type ProviderFactory = Arc<dyn Fn() -> OAuth2Provider + Send + Sync>;

type Registry = Mutex<BTreeMap<String, ProviderFactory>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn lock() -> std::sync::MutexGuard<'static, BTreeMap<String, ProviderFactory>> {
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The process-global custom OAuth2 provider registry (`auth.Providers`).
///
/// All methods are associated functions: the registry is global, so there is
/// no instance to construct. See the [module documentation](self).
#[derive(Debug, Clone, Copy)]
pub struct AuthProviders;

impl AuthProviders {
    /// Registers (or replaces) the factory for `name`.
    ///
    /// Returns `true` when a previous registration with the same name was
    /// replaced, mirroring a Go map assignment (which always overwrites).
    pub fn register<F>(name: impl Into<String>, factory: F) -> bool
    where
        F: Fn() -> OAuth2Provider + Send + Sync + 'static,
    {
        Self::register_factory(name, Arc::new(factory))
    }

    /// Registers a fixed provider template under `name`.
    ///
    /// Convenience over [`AuthProviders::register`] for a provider that needs
    /// no per-lookup construction: the template is cloned on every lookup.
    pub fn register_provider(name: impl Into<String>, provider: OAuth2Provider) -> bool {
        Self::register(name, move || provider.clone())
    }

    /// Registers an already shared factory.
    pub fn register_factory(name: impl Into<String>, factory: ProviderFactory) -> bool {
        lock().insert(name.into(), factory).is_some()
    }

    /// Materializes the registered provider `name`, if any.
    ///
    /// Only the custom registry is consulted; use [`resolve`] to fall back to
    /// the built-in [`oauth2::PROVIDERS`] table.
    pub fn get(name: &str) -> Option<OAuth2Provider> {
        lock().get(name).map(|factory| factory())
    }

    /// Whether `name` is registered.
    pub fn contains(name: &str) -> bool {
        lock().contains_key(name)
    }

    /// Registered names, sorted (`BTreeMap` order).
    pub fn names() -> Vec<String> {
        lock().keys().cloned().collect()
    }

    /// Removes a registration, returning `true` when it existed.
    pub fn unregister(name: &str) -> bool {
        lock().remove(name).is_some()
    }

    /// Removes every registration.
    ///
    /// Tests use this to leave the process-global registry empty; application
    /// code registers once at startup and never clears it.
    pub fn clear() {
        lock().clear();
    }
}

/// Resolves a provider template by name: the custom registry first, then the
/// built-in PocketBase v0.42.3 table.
///
/// This is `auth.NewProviderByName` for Ferrobase. A registered entry shadows a
/// built-in provider of the same name, so an application can override, for
/// example, the `github` endpoints without patching this crate.
#[must_use]
pub fn resolve(name: &str) -> Option<OAuth2Provider> {
    AuthProviders::get(name).or_else(|| oauth2::get(name).map(OAuth2Provider::from_defaults))
}

/// Like [`resolve`] but also accepts the Ferrobase extension providers
/// (`linkedin`, `slack`), matching
/// [`OAuth2Provider::from_extension`](crate::oauth2::OAuth2Provider::from_extension).
#[must_use]
pub fn resolve_with_extensions(name: &str) -> Option<OAuth2Provider> {
    AuthProviders::get(name)
        .or_else(|| oauth2::get_with_extensions(name).map(OAuth2Provider::from_defaults))
}

/// Serializes the tests that mutate the process-global registry.
///
/// Any test in this crate that registers, clears or unregisters a provider must
/// hold this lock; the parallel test harness otherwise lets one test observe
/// another's registration.
#[cfg(test)]
pub(crate) static REGISTRY_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Acquires [`REGISTRY_TEST_LOCK`], ignoring a poisoned lock.
#[cfg(test)]
pub(crate) fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn telegram() -> OAuth2Provider {
        OAuth2Provider::from_defaults(&crate::oauth2::ProviderDefaults {
            name: "telegram",
            display_name: "Telegram",
            auth_url: "https://oauth.telegram.org/auth",
            token_url: "https://oauth.telegram.org/token",
            user_info_url: "https://oauth.telegram.org/me",
            scopes: &["profile", "phone"],
            pkce: false,
            order: 200,
            upstream: false,
        })
    }

    #[test]
    fn register_lookup_and_unregister_round_trip() {
        let _guard = lock_registry();
        AuthProviders::clear();

        assert!(!AuthProviders::contains("telegram_test"));
        // A brand-new registration does not replace anything ...
        assert!(!AuthProviders::register_provider(
            "telegram_test",
            telegram()
        ));
        assert!(AuthProviders::contains("telegram_test"));
        assert_eq!(AuthProviders::names(), vec!["telegram_test".to_owned()]);

        let provider = AuthProviders::get("telegram_test").expect("registered provider");
        assert_eq!(provider.display_name, "Telegram");
        assert_eq!(provider.token_url, "https://oauth.telegram.org/token");

        // A second registration replaces the first, like a Go map assignment.
        let mut replacement = telegram();
        replacement.display_name = "Telegram 2".to_owned();
        assert!(AuthProviders::register_provider(
            "telegram_test",
            replacement
        ));
        assert_eq!(
            AuthProviders::get("telegram_test")
                .expect("replacement")
                .display_name,
            "Telegram 2"
        );

        assert!(AuthProviders::unregister("telegram_test"));
        assert!(!AuthProviders::unregister("telegram_test"));
        assert!(!AuthProviders::contains("telegram_test"));
    }

    #[test]
    fn factory_is_invoked_per_lookup() {
        let _guard = lock_registry();
        AuthProviders::clear();
        let calls = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&calls);
        AuthProviders::register("telegram_factory_test", move || {
            *counter.lock().unwrap() += 1;
            telegram()
        });

        let _ = AuthProviders::get("telegram_factory_test").expect("first");
        let _ = AuthProviders::get("telegram_factory_test").expect("second");
        assert_eq!(*calls.lock().unwrap(), 2);

        AuthProviders::clear();
    }

    #[test]
    fn resolve_prefers_the_registry_and_falls_back_to_builtins() {
        let _guard = lock_registry();
        AuthProviders::clear();

        // Built-in fallback.
        let github = resolve("github").expect("builtin github");
        assert_eq!(github.name, "github");
        assert_eq!(github.display_name, "GitHub");

        // A registered entry shadows the built-in provider with that name.
        let mut custom = oauth2::OAuth2Provider::new("wakatime").expect("wakatime defaults");
        custom.display_name = "WakaTime (custom)".to_owned();
        AuthProviders::register_provider("wakatime", custom);
        assert_eq!(
            resolve("wakatime")
                .expect("registered wakatime")
                .display_name,
            "WakaTime (custom)"
        );

        // Unknown names stay unknown, matching `auth.NewProviderByName`.
        assert!(resolve("telegram_unregistered").is_none());
        assert!(resolve_with_extensions("telegram_unregistered").is_none());
        assert!(resolve("linkedin").is_none(), "extensions are opt-in");
        assert!(resolve_with_extensions("linkedin").is_some());

        AuthProviders::clear();
    }
}
