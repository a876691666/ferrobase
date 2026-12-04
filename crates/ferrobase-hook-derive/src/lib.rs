//! Declarative hook attributes for Ferrobase.
//!
//! A PocketBase extension registers a hook by writing a function and binding
//! it to one of `AppHooks`' fields; Ferrobase's native surface is the typed,
//! asynchronous [`ferrobase_core::AsyncHook`], so the equivalent line is
//!
//! ```ignore
//! hooks.on_record_create.bind_tagged("posts", -1, |event| {
//!     Box::pin(async move { my_handler(event).await })
//! });
//! ```
//!
//! This crate removes the plumbing. The attribute is applied to an ordinary
//! `async fn` and expands to the untouched function plus one
//! [`ferrobase_api::decl::HookRegistration`] submitted to `inventory`, so the
//! function is still a normal Rust function (directly callable in a unit test)
//! and [`ferrobase_api::decl::install_all`] binds it onto the app at boot.
//!
//! ```ignore
//! use ferrobase_api::decl::{install_all, on_record_create};
//! use ferrobase_core::{AppHooks, RecordEvent, Result};
//!
//! #[on_record_create(collection = "posts", priority = -1)]
//! async fn stamp_title(event: &mut RecordEvent) -> Result<()> {
//!     let title = event.record.get_str("title");
//!     event.record.set("title", title.to_uppercase());
//!     Ok(())
//! }
//!
//! # fn main() {
//! let mut hooks = AppHooks::default();
//! install_all(&mut hooks);
//! # }
//! ```
//!
//! # Supported attributes
//!
//! | Attribute | `AppHooks` field | Event | Tag |
//! |---|---|---|---|
//! | `#[on_record_create]` | `on_record_create` | [`ferrobase_core::RecordEvent`] | collection |
//! | `#[on_record_update]` | `on_record_update` | `RecordEvent` | collection |
//! | `#[on_record_delete]` | `on_record_delete` | `RecordEvent` | collection |
//! | `#[on_records_list_query]` | `on_records_list_query` | [`ferrobase_core::RecordsListQueryEvent`] | collection |
//! | `#[on_record_view_query]` | `on_record_view_query` | [`ferrobase_core::RecordQueryEvent`] | collection |
//! | `#[on_mailer_send]` | `on_mailer_send` | [`ferrobase_core::MailerEvent`] | none |
//!
//! # Arguments
//!
//! * `collection = "posts"` binds one tag, `collection = ["posts", "docs"]`
//!   binds one handler per tag (each tag runs at most once per event).
//!   Omitting it binds an untagged handler that observes every collection.
//! * `priority = -1` is PocketBase's `Handler.Priority`: lower values run
//!   first. It is applied whichever binding the attribute uses — a tagged
//!   handler through [`ferrobase_core::AsyncHook::bind_tagged`], an untagged
//!   one through [`ferrobase_core::AsyncHook::bind_handler`], the Rust
//!   spelling of PocketBase's `Hook.Bind`. PocketBase sorts every registered
//!   handler by `Handler.Priority` regardless of tags
//!   (`tools/hook/hook.go:13-30,92-96`), so an untagged
//!   `#[on_record_create(priority = -1)]` really runs before a default-priority
//!   handler, and an untagged `#[on_mailer_send(priority = -2)]` before one
//!   bound at `0`.
//!
//! # The handler signature
//!
//! The function must be a free `async fn` whose first parameter is
//! `&mut <Event>` and whose return type is `ferrobase_core::Result<()>` (the
//! `Result<(), ferrobase_core::Error>` spelling is the same type). The
//! generated closure simply awaits it, so the handler's own semantics are
//! still the native `AsyncHook` semantics: mutations through the event are the
//! ones the pipeline applies, the first error stops the chain, and a chain
//! event (`next()`) still has to be driven by the handler itself.
//!
//! Registration is per crate, not per app: `inventory` collects every
//! annotated function in the final binary, and `install_all` binds them onto
//! the app (typically right after `App::new`/`bootstrap`).

use proc_macro::TokenStream;
use proc_macro2::{Delimiter, Span, TokenStream as TokenStream2, TokenTree};
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{Ident, LitInt, LitStr, Token};

/// The `AppHooks` slot an attribute binds to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HookKind {
    RecordCreate,
    RecordUpdate,
    RecordDelete,
    RecordsListQuery,
    RecordViewQuery,
    MailerSend,
}

impl HookKind {
    /// The `AppHooks` field name.
    const fn field(self) -> &'static str {
        match self {
            Self::RecordCreate => "on_record_create",
            Self::RecordUpdate => "on_record_update",
            Self::RecordDelete => "on_record_delete",
            Self::RecordsListQuery => "on_records_list_query",
            Self::RecordViewQuery => "on_record_view_query",
            Self::MailerSend => "on_mailer_send",
        }
    }

    /// The `ferrobase_api::decl::EventKind` variant.
    const fn variant(self) -> &'static str {
        match self {
            Self::RecordCreate => "RecordCreate",
            Self::RecordUpdate => "RecordUpdate",
            Self::RecordDelete => "RecordDelete",
            Self::RecordsListQuery => "RecordsListQuery",
            Self::RecordViewQuery => "RecordViewQuery",
            Self::MailerSend => "MailerSend",
        }
    }
}

/// Parsed attribute arguments (`collection = .., priority = ..`).
#[derive(Default)]
struct HookArgs {
    collections: Vec<LitStr>,
    priority: Option<i32>,
}

impl Parse for HookArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut args = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "collection" => {
                    if input.peek(syn::token::Bracket) {
                        let content;
                        syn::bracketed!(content in input);
                        while !content.is_empty() {
                            args.collections.push(content.parse::<LitStr>()?);
                            if content.peek(Token![,]) {
                                content.parse::<Token![,]>()?;
                            }
                        }
                    } else {
                        args.collections.push(input.parse::<LitStr>()?);
                    }
                }
                "priority" => {
                    let negative = input.parse::<Option<Token![-]>>()?.is_some();
                    let value: i32 = input.parse::<LitInt>()?.base10_parse()?;
                    args.priority = Some(if negative { -value } else { value });
                }
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown hook argument `{other}`; expected `collection` or `priority`"
                        ),
                    ));
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(args)
    }
}

/// Expands one attribute: the original item plus its `HookRegistration`.
fn expand(kind: HookKind, attr: TokenStream2, item: TokenStream2) -> TokenStream {
    match expand_inner(kind, attr, item) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_inner(
    kind: HookKind,
    attr: TokenStream2,
    item: TokenStream2,
) -> syn::Result<TokenStream2> {
    let args: HookArgs = syn::parse2(attr)?;
    let name = function_name(&item)?;
    validate_first_parameter(&item, &name)?;

    if kind == HookKind::MailerSend && !args.collections.is_empty() {
        return Err(syn::Error::new(
            name.span(),
            "`on_mailer_send` is an untagged hook and does not take `collection`",
        ));
    }

    let field = Ident::new(kind.field(), Span::call_site());
    let variant = Ident::new(kind.variant(), Span::call_site());
    let priority = proc_macro2::Literal::i32_suffixed(args.priority.unwrap_or(0));
    let collections: Vec<&LitStr> = args.collections.iter().collect();
    let event_kind = quote!(::ferrobase_api::decl::EventKind::#variant);

    let install = if collections.is_empty() {
        // PocketBase's `Handler.Priority` lives on the handler, not on a tag
        // (`tools/hook/hook.go:13-30`), and `Hook.Bind` sorts **every**
        // registered handler by it (`:92-96`). `AsyncHook::bind` has no priority
        // parameter, so an untagged declaration goes through `bind_handler`
        // (PocketBase's `Hook.Bind`) to keep the declared priority effective.
        // That also covers `on_mailer_send`, whose trigger is the untagged
        // chain, so the "mailer" tag the old binding used is unnecessary.
        quote! {
            __ferrobase_hooks.#field.bind_handler(
                ::ferrobase_core::async_hooks::Handler::new(|__ferrobase_event| {
                    ::std::boxed::Box::pin(async move {
                        #name(__ferrobase_event).await
                    })
                })
                .with_priority(#priority),
            );
        }
    } else {
        let binds = collections.iter().map(|tag| {
            quote! {
                __ferrobase_hooks
                    .#field
                    .bind_tagged(#tag, #priority, |__ferrobase_event| {
                        ::std::boxed::Box::pin(async move {
                            #name(__ferrobase_event).await
                        })
                    });
            }
        });
        quote!(#(#binds)*)
    };

    // `install` is a function pointer, so the submitted closure must not
    // capture; every name it uses is a static item (`#name`, `#field`) or its
    // own parameter.
    let registration = quote! {
        ::ferrobase_api::decl::__hook_submit! {
            ::ferrobase_api::decl::HookRegistration {
                event: #event_kind,
                tags: &[#(#collections),*],
                priority: #priority,
                install: |__ferrobase_hooks| {
                    #install
                },
            }
        }
    };

    // Emit the annotated function untouched (its visibility, attributes and
    // documentation stay) and the registration after it. The parameter name is
    // validated above but never reused: the generated closure calls the
    // function with its own `__ferrobase_event` binding.
    Ok(quote! {
        #item
        #registration
    })
}

/// Finds the function name in the annotated item.
fn function_name(item: &TokenStream2) -> syn::Result<Ident> {
    let mut tokens = item.clone().into_iter().peekable();
    let mut saw_async = false;
    while let Some(token) = tokens.next() {
        if let TokenTree::Ident(ident) = &token {
            if ident == "async" {
                saw_async = true;
            }
            if ident == "fn" {
                if !saw_async {
                    return Err(syn::Error::new(
                        ident.span(),
                        "declarative hooks must be `async fn`s",
                    ));
                }
                return match tokens.next() {
                    Some(TokenTree::Ident(name)) => Ok(name),
                    _ => Err(syn::Error::new(ident.span(), "expected a function name")),
                };
            }
        }
    }
    Err(syn::Error::new(
        Span::call_site(),
        "expected an `async fn` item",
    ))
}

/// Validates the first parameter (`event` in `event: &mut RecordEvent`).
///
/// The parameter only has to be a plain identifier (not `self`, `mut self` or a
/// pattern) for the generated call to make sense; its name is never reused,
/// because the generated closure passes its own `__ferrobase_event` binding.
fn validate_first_parameter(item: &TokenStream2, name: &Ident) -> syn::Result<()> {
    let mut after_name = false;
    for token in item.clone() {
        match token {
            TokenTree::Ident(ident) if !after_name && ident == *name => after_name = true,
            TokenTree::Group(group)
                if after_name && group.delimiter() == Delimiter::Parenthesis =>
            {
                for token in group.stream() {
                    match token {
                        TokenTree::Ident(ident) if ident == "mut" || ident == "ref" => {}
                        TokenTree::Ident(ident) if ident == "self" => {
                            return Err(syn::Error::new(
                                ident.span(),
                                "declarative hooks must be free functions, not methods",
                            ));
                        }
                        TokenTree::Ident(_) => return Ok(()),
                        _ => {
                            return Err(syn::Error::new(
                                name.span(),
                                "expected a named event parameter (`event: &mut <Event>`)",
                            ));
                        }
                    }
                }
                return Err(syn::Error::new(
                    name.span(),
                    "the handler must take one event parameter",
                ));
            }
            _ => {}
        }
    }
    Err(syn::Error::new(
        name.span(),
        "expected a function parameter",
    ))
}

/// Registers an async handler for PocketBase's `OnRecordCreate`.
#[proc_macro_attribute]
pub fn on_record_create(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(HookKind::RecordCreate, attr.into(), item.into())
}

/// Registers an async handler for PocketBase's `OnRecordUpdate`.
#[proc_macro_attribute]
pub fn on_record_update(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(HookKind::RecordUpdate, attr.into(), item.into())
}

/// Registers an async handler for PocketBase's `OnRecordDelete`.
#[proc_macro_attribute]
pub fn on_record_delete(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(HookKind::RecordDelete, attr.into(), item.into())
}

/// Registers an async handler for PocketBase's `OnRecordsListQuery`.
#[proc_macro_attribute]
pub fn on_records_list_query(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(HookKind::RecordsListQuery, attr.into(), item.into())
}

/// Registers an async handler for PocketBase's `OnRecordViewQuery`.
#[proc_macro_attribute]
pub fn on_record_view_query(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(HookKind::RecordViewQuery, attr.into(), item.into())
}

/// Registers an async handler for PocketBase's `OnMailerSend`.
#[proc_macro_attribute]
pub fn on_mailer_send(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand(HookKind::MailerSend, attr.into(), item.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::ToTokens;

    fn rendered(build: &str, self_ty: &str) -> String {
        let path: syn::Path = syn::parse_str(build).unwrap();
        let ty: syn::Path = syn::parse_str(self_ty).unwrap();
        build_call(&path, &ty).to_string()
    }

    /// `build = Self::from_app` is written where `Self` is the handler, but the
    /// generated `impl` makes `Self` the build struct — so the leading `Self`
    /// must become the real type. Get this wrong and every `build =` fails with
    /// a confusing "no function from_app on __X_Y_BUILD".
    #[test]
    fn build_path_rewrites_the_leading_self() {
        assert_eq!(
            rendered("Self::from_app", "Configured"),
            "Configured :: from_app (__app)"
        );
    }

    /// A generic impl target must keep its arguments: dropping them leaves the
    /// parameters uninferable at the call site.
    #[test]
    fn build_path_keeps_the_self_type_arguments() {
        assert_eq!(
            rendered("Self::from_app", "GenericProbe < u8 >"),
            "GenericProbe :: < u8 > :: from_app (__app)"
        );
    }

    /// `Self::<u8>` puts explicit arguments on the `Self` segment itself. That
    /// is not type-checked Rust — `build = ...` is macro input, so rustc never
    /// sees it — which is exactly why the rewrite owns this case: the arguments
    /// have to move onto the type path (`GenericProbe::<u8>::from_app`), because
    /// a second turbofish (`GenericProbe<T>::<u8>`) does not parse.
    #[test]
    fn turbofish_on_self_replaces_the_self_type_arguments() {
        assert_eq!(
            rendered("Self::<u8>::from_app", "GenericProbe < u16 >"),
            "GenericProbe :: < u8 > :: from_app (__app)"
        );
    }

    /// A bare `Self` is a constructor call, so it must not gain a `::`.
    #[test]
    fn bare_self_is_a_constructor_call() {
        assert_eq!(rendered("Self", "Probe"), "Probe (__app)");
    }

    /// A path that does not start with `Self` is a free function and is passed
    /// through untouched — it is already a value path.
    #[test]
    fn a_free_function_path_is_left_alone() {
        assert_eq!(
            rendered("builders :: probe", "Ignored"),
            "builders :: probe (__app)"
        );
    }

    /// Nested segments survive: only the first segment is replaced.
    #[test]
    fn build_path_keeps_the_trailing_segments() {
        assert_eq!(
            rendered("Self::Factory::make", "Probe"),
            "Probe :: Factory :: make (__app)"
        );
    }

    #[test]
    fn parses_one_collection_and_priority() {
        let args: HookArgs = syn::parse_str("collection = \"posts\", priority = -1").unwrap();
        assert_eq!(args.collections.len(), 1);
        assert_eq!(args.collections[0].value(), "posts");
        assert_eq!(args.priority, Some(-1));
    }

    #[test]
    fn parses_a_collection_list() {
        let args: HookArgs = syn::parse_str("collection = [\"posts\", \"docs\",]").unwrap();
        let values: Vec<String> = args.collections.iter().map(LitStr::value).collect();
        assert_eq!(values, ["posts", "docs"]);
        assert_eq!(args.priority, None);
    }

    #[test]
    fn rejects_an_unknown_argument() {
        assert!(syn::parse_str::<HookArgs>("collectionz = \"posts\"").is_err());
    }

    #[test]
    fn finds_the_function_and_validates_the_event_parameter() {
        let item: TokenStream2 = quote! {
            pub async fn stamp(event: &mut ferrobase_core::RecordEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        let name = function_name(&item).unwrap();
        assert_eq!(name.to_string(), "stamp");
        validate_first_parameter(&item, &name).unwrap();
    }

    #[test]
    fn rejects_a_sync_function() {
        let item: TokenStream2 = quote! {
            fn stamp(event: &mut ferrobase_core::RecordEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        assert!(function_name(&item).is_err());
    }

    #[test]
    fn expands_to_the_function_plus_a_registration() {
        let attr: TokenStream2 = quote!(collection = "posts", priority = -1);
        let item: TokenStream2 = quote! {
            async fn stamp(event: &mut ferrobase_core::RecordEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        let expanded = expand_inner(HookKind::RecordCreate, attr, item)
            .unwrap()
            .to_string();
        assert!(expanded.contains("async fn stamp"));
        assert!(expanded.contains("on_record_create"));
        assert!(expanded.contains("RecordCreate"));
        assert!(expanded.contains("bind_tagged"));
        assert!(expanded.contains("\"posts\""));
    }

    #[test]
    fn untagged_record_hook_keeps_its_priority_through_bind_handler() {
        let attr: TokenStream2 = quote!(priority = -1);
        let item: TokenStream2 = quote! {
            async fn stamp(event: &mut ferrobase_core::RecordEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        let expanded = expand_inner(HookKind::RecordCreate, attr, item)
            .unwrap()
            .to_string();
        // An untagged handler is PocketBase's `Hook.Bind`, which is where its
        // `Handler.Priority` still decides the trigger position; `bind` alone
        // would silently drop it.
        assert!(expanded.contains("bind_handler"), "EXPANSION: {expanded}");
        assert!(!expanded.contains("bind_tagged"), "EXPANSION: {expanded}");
        // TokenStream::to_string separates the sign from the literal, so
        // compare whitespace-insensitively.
        let compact: String = expanded.split_whitespace().collect();
        assert!(compact.contains("-1i32"), "EXPANSION: {expanded}");
    }

    #[test]
    fn untagged_record_hook_without_a_priority_binds_the_default() {
        let item: TokenStream2 = quote! {
            async fn stamp(event: &mut ferrobase_core::RecordEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        let expanded = expand_inner(HookKind::RecordCreate, TokenStream2::new(), item)
            .unwrap()
            .to_string();
        assert!(expanded.contains("bind_handler"), "EXPANSION: {expanded}");
        assert!(!expanded.contains("bind_tagged"), "EXPANSION: {expanded}");
        let compact: String = expanded.split_whitespace().collect();
        assert!(compact.contains("0i32"), "EXPANSION: {expanded}");
    }

    #[test]
    fn mailer_hook_keeps_the_priority_through_the_untagged_binding() {
        let attr: TokenStream2 = quote!(priority = -2);
        let item: TokenStream2 = quote! {
            async fn stamp(event: &mut ferrobase_core::MailerEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        let expanded = expand_inner(HookKind::MailerSend, attr, item)
            .unwrap()
            .to_string();
        // `on_mailer_send` is triggered as an untagged chain, so it binds
        // untagged too; the priority is what puts it before a `0` handler.
        assert!(expanded.contains("bind_handler"), "EXPANSION: {expanded}");
        assert!(!expanded.contains("bind_tagged"), "EXPANSION: {expanded}");
        let compact: String = expanded.split_whitespace().collect();
        assert!(compact.contains("-2i32"), "EXPANSION: {expanded}");
    }

    #[test]
    fn mailer_hook_rejects_a_collection() {
        let attr: TokenStream2 = quote!(collection = "posts");
        let item: TokenStream2 = quote! {
            async fn stamp(event: &mut ferrobase_core::MailerEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        assert!(expand_inner(HookKind::MailerSend, attr, item).is_err());
    }

    #[test]
    fn quoted_tokens_are_kept_verbatim() {
        let attr: TokenStream2 = TokenStream2::new();
        let item: TokenStream2 = quote! {
            /// Doc kept.
            #[allow(dead_code)]
            async fn stamp(event: &mut ferrobase_core::RecordEvent) -> ferrobase_core::Result<()> {
                Ok(())
            }
        };
        let expanded = expand_inner(HookKind::RecordViewQuery, attr, item)
            .unwrap()
            .to_token_stream()
            .to_string();
        assert!(expanded.contains("Doc kept"));
    }
}

// ---------------------------------------------------------------------------
// `#[hook]` — declarative registration on an `impl` block
// ---------------------------------------------------------------------------

/// Parsed `#[hook(...)]` arguments.
///
/// ```ignore
/// #[hook(module = "audit", RecordCreateSuccess, tags = ["posts"], priority = -1)]
/// ```
struct HookDeclArgs {
    module: LitStr,
    slot: Ident,
    tags: Vec<LitStr>,
    priority: Option<i32>,
    /// `#[hook(..., default)]` opts into constructing the handler from
    /// [`Default`], which is what makes it installable by selector. Without it
    /// the handler is stateful and only `*_with_instance` can bind it.
    default: bool,
    /// `#[hook(..., build = Self::from_app)]` reads the app to construct the
    /// handler, which is how a configured handler (one that snapshots settings)
    /// stays installable by selector. Mutually exclusive with `default`.
    build: Option<syn::Path>,
}

impl Parse for HookDeclArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut module: Option<LitStr> = None;
        let mut slot: Option<Ident> = None;
        let mut tags: Vec<LitStr> = Vec::new();
        let mut priority: Option<i32> = None;
        let mut default = false;
        // `build = <path>`: construct the handler from the running app.
        let mut build: Option<syn::Path> = None;

        while !input.is_empty() {
            if input.peek(Ident) && input.peek2(Token![=]) {
                let key: Ident = input.parse()?;
                input.parse::<Token![=]>()?;
                match key.to_string().as_str() {
                    "module" => module = Some(input.parse()?),
                    "tags" => {
                        let content;
                        syn::bracketed!(content in input);
                        while !content.is_empty() {
                            tags.push(content.parse()?);
                            if content.peek(Token![,]) {
                                content.parse::<Token![,]>()?;
                            }
                        }
                    }
                    "priority" => {
                        let lit: LitInt = input.parse()?;
                        priority = Some(lit.base10_parse()?);
                    }
                    "build" => {
                        // `build = Self::from_app` — a path to a function that
                        // takes `&App` and returns the handler instance.
                        let path: syn::Path = input.parse()?;
                        build = Some(path);
                    }
                    other => {
                        return Err(syn::Error::new(
                            key.span(),
                            format!(
                                "unknown `#[hook]` argument `{other}`; \
                                 expected module, tags, priority, default or build"
                            ),
                        ));
                    }
                }
            } else {
                let ident: Ident = input.parse()?;
                if ident == "default" {
                    default = true;
                    if input.peek(Token![,]) {
                        input.parse::<Token![,]>()?;
                    }
                    continue;
                }
                if slot.is_some() {
                    return Err(syn::Error::new(
                        ident.span(),
                        "`#[hook]` takes exactly one slot",
                    ));
                }
                slot = Some(ident);
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }

        let module = module.ok_or_else(|| {
            syn::Error::new(
                Span::call_site(),
                "`#[hook]` requires `module = \"...\"`: it selects the handlers at install \
                 time, so it must be explicit",
            )
        })?;
        let slot = slot.ok_or_else(|| {
            syn::Error::new(
                Span::call_site(),
                "`#[hook]` requires a slot, e.g. `RecordCreateSuccess`",
            )
        })?;
        if default && build.is_some() {
            return Err(syn::Error::new(
                slot.span(),
                "`default` and `build` are mutually exclusive: `default` constructs the handler \
                 with `Default::default()`, `build` constructs it from the app. Pick one.",
            ));
        }

        Ok(Self {
            module,
            slot,
            tags,
            priority,
            default,
            build,
        })
    }
}

/// Declares a handler on an `impl Hook<Event>` block and registers it under
/// `module`.
///
/// It does **not** accept an `impl Middleware<Event>`: `Middleware` is a
/// different trait (its `call` returns the downstream value, not `Result<()>`),
/// and no hook slot uses it. Applying `#[hook]` to a `Middleware` impl fails to
/// compile — pinned by `crates/ferrobase-api/tests/ui/hook_on_middleware.rs`,
/// which `ferrobase-api`'s `compile_fail` harness runs.
#[proc_macro_attribute]
pub fn hook(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match syn::parse::<HookDeclArgs>(attr) {
        Ok(args) => args,
        Err(error) => return error.into_compile_error().into(),
    };
    let block = match syn::parse::<syn::ItemImpl>(item) {
        Ok(block) => block,
        Err(error) => return error.into_compile_error().into(),
    };
    match expand_hook(args, block) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_hook(args: HookDeclArgs, block: syn::ItemImpl) -> syn::Result<TokenStream2> {
    // The trait path only has to exist: the macro emits the block unchanged, so
    // the compiler still checks that `Hook<Event>` is really implemented.
    if block.trait_.is_none() {
        return Err(syn::Error::new_spanned(
            &block,
            "`#[hook]` must be applied to `impl Hook<Event> for Type`",
        ));
    }

    let self_ty = match &*block.self_ty {
        syn::Type::Path(path) => path.path.clone(),
        other => {
            return Err(syn::Error::new_spanned(
                other,
                "`#[hook]` needs a plain type",
            ));
        }
    };

    let has_call = block.items.iter().any(|member| match member {
        syn::ImplItem::Fn(function) => function.sig.ident == "call",
        _ => false,
    });
    if !has_call {
        return Err(syn::Error::new_spanned(
            &block,
            "`#[hook]` implementation must define `async fn call(&self, ctx: &mut Ctx<'_, Event>)`",
        ));
    }

    let module = &args.module;
    let slot = &args.slot;
    let tags: Vec<&LitStr> = args.tags.iter().collect();
    let priority = proc_macro2::Literal::i32_suffixed(args.priority.unwrap_or(0));

    // `RecordCreateSuccess` -> `on_record_create_success`. Splitting on the
    // CamelCase boundary matters for acronym runs (`RecordAuthWithOtpRequest`
    // must become `on_record_auth_with_otp_request`, not `o_t_p`).
    let field = Ident::new(
        &format!("on_{}", snake_case(&slot.to_string())),
        slot.span(),
    );

    // The slot name as it appears in `HookOrigin`, so a stacked `impl` can tell
    // its three bindings apart in a log line.
    let slot_name = LitStr::new(&snake_case(&slot.to_string()), slot.span());

    let type_name = self_ty
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default();
    let decl_ident = Ident::new(
        &format!(
            "{}_{}_DECL",
            shouty_snake_case(&type_name),
            shouty_snake_case(&slot.to_string())
        ),
        self_ty
            .segments
            .last()
            .map_or_else(Span::call_site, |segment| segment.ident.span()),
    );

    // The handler is created once per install and shared by every event through
    // an `Arc`, so struct fields keep their state across events without a
    // per-call clone.
    let binder = if tags.is_empty() {
        quote! {
            let __hook = ::std::sync::Arc::new(
                <#self_ty as ::std::default::Default>::default(),
            );
            __ferrobase_hooks.#field.bind_handler(
                ::ferrobase_core::async_hooks::Handler::new(move |__ferrobase_event| {
                    let __hook = ::std::sync::Arc::clone(&__hook);
                    ::std::boxed::Box::pin(async move {
                        let mut __ferrobase_ctx =
                            ::ferrobase_core::hook_ctx::Ctx::with_origin(
                                __ferrobase_event,
                                #module,
                                #slot_name,
                                ::std::stringify!(#self_ty),
                            );
                        ::ferrobase_core::hook_ctx::Hook::call(&*__hook, &mut __ferrobase_ctx)
                            .await
                    })
                })
                .with_priority(#priority),
            );
        }
    } else {
        let binds = tags.iter().map(|tag| {
            quote! {
                {
                    let __hook = ::std::sync::Arc::clone(&__hook_all);
                    __ferrobase_hooks.#field.bind_tagged(
                        #tag,
                        #priority,
                        move |__ferrobase_event| {
                            let __hook = ::std::sync::Arc::clone(&__hook);
                            ::std::boxed::Box::pin(async move {
                                let mut __ferrobase_ctx =
                                    ::ferrobase_core::hook_ctx::Ctx::with_origin(
                                __ferrobase_event,
                                #module,
                                #slot_name,
                                ::std::stringify!(#self_ty),
                            );
                                ::ferrobase_core::hook_ctx::Hook::call(
                                    &*__hook,
                                    &mut __ferrobase_ctx,
                                )
                                .await
                            })
                        },
                    );
                }
            }
        });
        quote! {
            let __hook_all = ::std::sync::Arc::new(
                <#self_ty as ::std::default::Default>::default(),
            );
            #(#binds)*
        }
    };

    // The stateful entry point. `#[hook]` cannot construct a handler that owns
    // business state (a sink, a counter, a config snapshot) because that would
    // need `Default`; this generated function takes the instance from the
    // caller, so `self.<field>` works and the type stays known at the call
    // site.
    let with_instance_ident = Ident::new(
        &format!(
            "{}_with_instance_{}",
            snake_case(&type_name),
            snake_case(&slot.to_string())
        ),
        self_ty
            .segments
            .last()
            .map_or_else(Span::call_site, |segment| segment.ident.span()),
    );
    // The binder is emitted three times: for `install` (stateless), for
    // `*_with_instance` (caller-built), and for `build =` (app-built). Only the
    // expression naming the registry differs, so it is a parameter.
    let make_bind_body = |hooks: proc_macro2::TokenStream| -> proc_macro2::TokenStream {
        if tags.is_empty() {
            quote! {
                (#hooks).#field.bind_handler(
                    ::ferrobase_core::async_hooks::Handler::new(move |__ferrobase_event| {
                        let __hook = ::std::sync::Arc::clone(&__hook);
                        ::std::boxed::Box::pin(async move {
                            let mut __ferrobase_ctx =
                                ::ferrobase_core::hook_ctx::Ctx::with_origin(
                                    __ferrobase_event,
                                    #module,
                                    #slot_name,
                                    ::std::stringify!(#self_ty),
                                );
                            ::ferrobase_core::hook_ctx::Hook::call(&*__hook, &mut __ferrobase_ctx)
                                .await
                        })
                    })
                    .with_priority(#priority),
                );
            }
        } else {
            let binds = tags.iter().map(|tag| {
                quote! {
                    {
                        let __hook = ::std::sync::Arc::clone(&__hook_all);
                        (#hooks).#field.bind_tagged(
                            #tag,
                            #priority,
                            move |__ferrobase_event| {
                                let __hook = ::std::sync::Arc::clone(&__hook);
                                ::std::boxed::Box::pin(async move {
                                    let mut __ferrobase_ctx =
                                        ::ferrobase_core::hook_ctx::Ctx::with_origin(
                                    __ferrobase_event,
                                    #module,
                                    #slot_name,
                                    ::std::stringify!(#self_ty),
                                );
                                    ::ferrobase_core::hook_ctx::Hook::call(
                                        &*__hook,
                                        &mut __ferrobase_ctx,
                                    )
                                    .await
                                })
                            },
                        );
                    }
                }
            });
            quote! {
                let __hook_all = ::std::sync::Arc::clone(&__hook);
                #(#binds)*
            }
        }
    };
    let bind_body = make_bind_body(quote! { __ferrobase_hooks });
    let with_instance = quote! {
        /// Binds this handler with a caller-built instance.
        ///
        /// Use it when the handler owns business state (a sink, a counter, a
        /// config snapshot); `Default` alone cannot build those.
        #[allow(dead_code)]
        pub fn #with_instance_ident(
            __ferrobase_hooks: &mut ::ferrobase_core::AppHooks,
            __instance: #self_ty,
        ) {
            let __hook = ::std::sync::Arc::new(__instance);
            #bind_body
        }
    };

    // `build = path`: the handler is constructed from the running app, so the
    // declaration carries an `ErasedBuild` instead of an installer that only
    // sees the registry.
    //
    // The struct name carries the slot *and* the module so this one item cannot
    // collide when two declarations share a type name and slot but differ in
    // `module = "..."`. That is narrower than it sounds: the `*_DECL` const and
    // the `*_with_instance_*` installer are still named from type + slot only,
    // so such a pair still collides on those two names (loudly, as a duplicate
    // definition). Widening those would rename every existing declaration, so
    // the limitation is documented rather than fixed.
    let (build_impl, build_value) = match &args.build {
        None => (quote! {}, quote! { ::std::option::Option::None }),
        Some(path) => {
            let build_struct = Ident::new(
                &format!(
                    "__{}_{}_{}_BUILD",
                    shouty_snake_case(&type_name),
                    module_fragment(&module.value()),
                    shouty_snake_case(&slot.to_string())
                ),
                self_ty
                    .segments
                    .last()
                    .map_or_else(Span::call_site, |segment| segment.ident.span()),
            );
            // `build = Self::from_app` is written on the user's `impl`, where
            // `Self` means the handler. Inside the generated `impl` it would
            // mean the build struct, so the leading `Self` is rewritten to the
            // real type; the rest of the path is kept verbatim (see
            // `build_call` for why that matters).
            let call = build_call(path, &self_ty);
            // Reading the app and mutating the registry are sequenced: the
            // `Arc::new` below ends the immutable borrow.
            let app_bind_body = make_bind_body(quote! { __app.hooks_mut() });
            let item = quote! {
                #[doc(hidden)]
                #[allow(non_camel_case_types, dead_code)]
                pub struct #build_struct;

                impl ::ferrobase_api::hook_registry::ErasedBuild for #build_struct {
                    fn bind(&self, __app: &mut ::ferrobase_core::App) {
                        // Phase one: read the app. This borrow ends here.
                        let __hook = ::std::sync::Arc::new(#call);
                        // Phase two: write the registry.
                        #app_bind_body
                    }
                }
            };
            (item, quote! { ::std::option::Option::Some(&#build_struct) })
        }
    };

    // A stateful handler has no meaningful `Default`, so its declaration cannot
    // carry an installer: the instance has to come from the caller. Omitting
    // `install` keeps the declaration — and therefore `Selector`, conflict
    // detection and the generated `*_with_instance` — usable either way.
    let install_value = if args.default {
        quote! { ::std::option::Option::Some(|__ferrobase_hooks| { #binder }) }
    } else {
        quote! { ::std::option::Option::None }
    };
    let decl = quote! {
        #[doc(hidden)]
        #[allow(non_upper_case_globals, dead_code)]
        pub const #decl_ident: ::ferrobase_api::hook_registry::HookDecl =
            ::ferrobase_api::hook_registry::HookDecl {
                // The bare type name, as the design's diagnostics show it.
                // Stacked declarations (one handler bound to several slots)
                // share this id: `id` names the *handler*, not the
                // declaration. The `slot` is what tells the bindings apart,
                // together with `module`.
                id: ::std::stringify!(#self_ty),
                module: #module,
                slot: ::ferrobase_api::hook_registry::Slot::#slot,
                tags: &[#(#tags),*],
                priority: #priority,
                install: #install_value,
                build: #build_value,
            };
    };

    // The declaration is submitted so `install_all` can find it at link time.
    // `inventory` takes the value by value, so the `const` above stays the
    // single source and the submission clones it field by field.
    let submit = quote! {
        ::ferrobase_api::decl::__hook_submit! {
            ::ferrobase_api::hook_registry::HookDecl {
                id: #decl_ident.id,
                module: #decl_ident.module,
                slot: #decl_ident.slot,
                tags: #decl_ident.tags,
                priority: #decl_ident.priority,
                install: #decl_ident.install,
                build: #decl_ident.build,
            }
        }
    };

    Ok(quote! {
        #block
        #decl
        #build_impl
        #submit
        #with_instance
    })
}

/// Builds the constructor call a `build = <path>` declaration emits.
///
/// The path is written on the user's `impl`, where a leading `Self` is the
/// handler. Inside the generated `impl ErasedBuild for __*_BUILD` the same
/// tokens would mean the unit build struct, so `Self` is rewritten to the
/// concrete type. Everything after it is kept **with its generic arguments**:
/// dropping them (`Self::B::<C>::f` -> `Type::B::f`) silently names a
/// different item, and a bare `Self` must not become the invalid
/// `Type::(__app)`.
fn build_call(path: &syn::Path, self_ty: &syn::Path) -> TokenStream2 {
    let Some(first) = path.segments.first() else {
        // `syn::Path` is never empty, but a non-`Self` fallback is still a
        // valid call expression, so there is nothing to special-case.
        return quote! { #path(__app) };
    };
    if first.ident != "Self" {
        // A free function path is already a value path.
        return quote! { #path(__app) };
    }

    // `Self::<C>` puts explicit arguments on the `Self` segment itself.
    // `Self` is already the impl's fully-applied type, so the only spelling
    // that keeps those arguments is to apply them to the type path
    // (`Foo::<C>`); a second turbofish (`Foo<T>::<C>`) does not parse.
    let mut callee_ty = self_ty.clone();
    if !matches!(first.arguments, syn::PathArguments::None)
        && let Some(last) = callee_ty.segments.last_mut()
    {
        last.arguments = first.arguments.clone();
    }
    let callee = value_path(&callee_ty);
    let rest: Vec<TokenStream2> = path
        .segments
        .iter()
        .skip(1)
        .map(segment_value_path)
        .collect();
    if rest.is_empty() {
        // Bare `Self` is a constructor call (`Self(app)`), so no `::`.
        quote! { #callee(__app) }
    } else {
        quote! { #callee::#(#rest)::*(__app) }
    }
}

/// Renders one path segment for expression position.
///
/// `PathArguments` keeps the spelling it was parsed with, so a type path
/// written `Foo<T>` (no `::` before `<`) would render as `Foo<T>` — illegal in
/// an expression path. An expression path always needs the turbofish, so the
/// separator is forced on regardless of how the user wrote the path.
fn segment_value_path(segment: &syn::PathSegment) -> TokenStream2 {
    let ident = &segment.ident;
    match &segment.arguments {
        syn::PathArguments::None => quote!(#ident),
        syn::PathArguments::AngleBracketed(arguments) => {
            let arguments = syn::AngleBracketedGenericArguments {
                colon2_token: Some(syn::token::PathSep::default()),
                ..arguments.clone()
            };
            quote!(#ident #arguments)
        }
        // `Fn(A) -> B` sugar is only legal in a bound, never in a value path;
        // emitting it unchanged keeps the user's tokens rather than inventing
        // a different shape.
        syn::PathArguments::Parenthesized(arguments) => quote!(#ident #arguments),
    }
}

/// Renders a type path as an *expression* path.
///
/// `Foo<T>` is valid in type position but not in expression position:
/// `Foo<T>::f` parses as a comparison. Re-spelling the arguments as a
/// turbofish (`Foo::<T>::f`) is the shape a value path needs.
fn value_path(self_ty: &syn::Path) -> TokenStream2 {
    let mut tokens = TokenStream2::new();
    if self_ty.leading_colon.is_some() {
        tokens.extend(quote!(::));
    }
    for (index, segment) in self_ty.segments.iter().enumerate() {
        if index > 0 {
            tokens.extend(quote!(::));
        }
        tokens.extend(segment_value_path(segment));
    }
    tokens
}

/// `RecordCreateSuccess` -> `record_create_success`.
///
/// Splits on uppercase runs so acronyms stay together: `Otp` and `Oauth2`
/// become `otp` and `oauth2` rather than being split per letter.
fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(chars.len() + 8);
    for (index, &ch) in chars.iter().enumerate() {
        if ch.is_uppercase() && index > 0 {
            let previous = chars[index - 1];
            let next = chars.get(index + 1).copied();
            let next_is_lower = next.is_some_and(|next| next.is_lowercase());
            // A word boundary sits at `lower|Upper` and at `UPPERUpper`, which
            // is what splits `HTTPServer` into `http_server`.
            //
            // The second rule must not fire inside a mixed acronym such as
            // `OAuth2`: its `A` follows an uppercase letter yet begins no new
            // word, because the capital run before it is only the leading
            // letter of the name. A boundary is therefore inserted only when
            // the capital run before the current letter is at least two long
            // *and* the run does not start the name.
            let run_before = chars[..index]
                .iter()
                .rev()
                .take_while(|ch| ch.is_uppercase())
                .count();
            let splits_capital_run = next_is_lower && previous.is_uppercase() && run_before >= 2;
            if previous.is_lowercase() || previous.is_numeric() || splits_capital_run {
                out.push('_');
            }
        }
        out.extend(ch.to_lowercase());
    }
    out
}

/// `AuditHook` -> `AUDIT_HOOK`.
fn shouty_snake_case(name: &str) -> String {
    snake_case(name).to_ascii_uppercase()
}

/// Turns a logical `module = "..."` value into an identifier fragment.
///
/// A module is a namespace string, not an identifier: `"snapshot::configured"`
/// contains `::`, `"background-jobs"` a `-`, and neither can appear in a
/// struct name. Every non-alphanumeric character becomes `_`, then the result
/// is upper-snake-cased like the type and slot already are. Names that differ
/// only in punctuation still normalise together (`"a-b"` / `"a_b"`), which is
/// acceptable for a generated, `#[doc(hidden)]` marker.
fn module_fragment(module: &str) -> String {
    let normalized: String = module
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    shouty_snake_case(&normalized)
}

#[cfg(test)]
mod snake_case_tests {
    use super::snake_case;

    #[test]
    fn splits_camel_case() {
        assert_eq!(snake_case("RecordCreateSuccess"), "record_create_success");
        assert_eq!(snake_case("Bootstrap"), "bootstrap");
    }

    #[test]
    fn keeps_acronyms_together() {
        assert_eq!(
            snake_case("RecordAuthWithOtpRequest"),
            "record_auth_with_otp_request"
        );
        assert_eq!(
            snake_case("RecordAuthWithOauth2Request"),
            "record_auth_with_oauth2_request"
        );
        assert_eq!(
            snake_case("RecordRequestEmailChangeRequest"),
            "record_request_email_change_request"
        );
    }

    #[test]
    fn keeps_acronym_then_lowercase_word_together() {
        // A user struct named after an acronym followed by a word used to be
        // split at the acronym's second letter:  became
        // , which silently produced a different generated
        // function name than the caller wrote.
        assert_eq!(snake_case("OAuth2SignupHook"), "oauth2_signup_hook");
        assert_eq!(snake_case("OTPVerifyHook"), "otp_verify_hook");
        assert_eq!(snake_case("HTTPServerHook"), "http_server_hook");
        assert_eq!(snake_case("IDHook"), "id_hook");
    }
}

// ---------------------------------------------------------------------------
// `#[route]` and `#[controller]` — declarative HTTP routes
// ---------------------------------------------------------------------------

/// Parsed `#[route(...)]` arguments.
struct RouteArgs {
    module: LitStr,
    method: Ident,
    path: LitStr,
    name: Option<LitStr>,
}

impl Parse for RouteArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut module: Option<LitStr> = None;
        let mut method: Option<Ident> = None;
        let mut path: Option<LitStr> = None;
        let mut name: Option<LitStr> = None;

        while !input.is_empty() {
            if input.peek(Ident) && input.peek2(Token![=]) {
                let key: Ident = input.parse()?;
                input.parse::<Token![=]>()?;
                match key.to_string().as_str() {
                    "module" => module = Some(input.parse()?),
                    "name" => name = Some(input.parse()?),
                    "auth" | "body_limit" | "rate_limit" => {
                        return Err(syn::Error::new(
                            key.span(),
                            format!(
                                "`{key}` is not wired yet; only module, name, method and path \
                                 are supported"
                            ),
                        ));
                    }
                    other => {
                        return Err(syn::Error::new(
                            key.span(),
                            format!(
                                "unknown `#[route]` argument `{other}`; \
                                 expected module, name, or a method"
                            ),
                        ));
                    }
                }
            } else {
                let ident: Ident = input.parse()?;
                if method.is_some() {
                    // The second bare identifier is the path only when it was
                    // written as a string; report the expected shape instead of
                    // a confusing parse error.
                    return Err(syn::Error::new(
                        ident.span(),
                        "expected `#[route(module = \"...\", GET, \"/path\")]`",
                    ));
                }
                method = Some(ident);
                input.parse::<Token![,]>()?;
                path = Some(input.parse()?);
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }

        Ok(Self {
            module: module.ok_or_else(|| {
                syn::Error::new(Span::call_site(), "`#[route]` requires `module = \"...\"`")
            })?,
            method: method.ok_or_else(|| {
                syn::Error::new(
                    Span::call_site(),
                    "`#[route]` requires a method, e.g. `GET`",
                )
            })?,
            path: path.ok_or_else(|| {
                syn::Error::new(Span::call_site(), "`#[route]` requires a path string")
            })?,
            name,
        })
    }
}

/// Declares one HTTP route and emits a `RouteEntry` factory.
#[proc_macro_attribute]
pub fn route(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match syn::parse::<RouteArgs>(attr) {
        Ok(args) => args,
        Err(error) => return error.into_compile_error().into(),
    };
    let function = match syn::parse::<syn::ItemFn>(item) {
        Ok(function) => function,
        Err(error) => return error.into_compile_error().into(),
    };

    let name = function.sig.ident.clone();
    let module = &args.module;
    let path = &args.path;
    let entry_ident = Ident::new(
        &format!("{}_ROUTE", shouty_snake_case(&name.to_string())),
        name.span(),
    );
    let method_str = args.method.to_string().to_uppercase();
    let method_call = Ident::new(&args.method.to_string().to_lowercase(), args.method.span());
    let handler_name = args
        .name
        .clone()
        .unwrap_or_else(|| LitStr::new(&name.to_string(), name.span()));

    let expanded = quote! {
        #function

        #[doc(hidden)]
        #[allow(non_snake_case, dead_code)]
        pub fn #entry_ident() -> ::ferrobase_api::route_decl::RouteEntry {
            ::ferrobase_api::route_decl::RouteEntry {
                module: #module,
                method: ::std::string::String::from(#method_str),
                path: ::std::string::String::from(#path),
                handler: #handler_name,
                spec: ::ferrobase_api::server::RouteSpec::#method_call(#path, #name),
            }
        }
    };
    expanded.into()
}

/// Parsed `#[controller(...)]` arguments.
struct ControllerArgs {
    module: LitStr,
    prefix: LitStr,
}

impl Parse for ControllerArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut module: Option<LitStr> = None;
        let mut prefix: Option<LitStr> = None;
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "module" => module = Some(input.parse()?),
                "prefix" => prefix = Some(input.parse()?),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown `#[controller]` argument `{other}`; \
                             expected module and prefix"
                        ),
                    ));
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(Self {
            module: module.ok_or_else(|| {
                syn::Error::new(
                    Span::call_site(),
                    "`#[controller]` requires `module = \"...\"`",
                )
            })?,
            prefix: prefix.ok_or_else(|| {
                syn::Error::new(
                    Span::call_site(),
                    "`#[controller]` requires `prefix = \"...\"`",
                )
            })?,
        })
    }
}

/// Groups route methods under one path prefix.
///
/// This is PocketBase's `RouterGroup` shape, **not** a NestJS controller
/// instance: no `self`, no constructor, no dependency injection. The app is
/// reached through the request context (`ctx.app()`), exactly as PocketBase
/// handlers reach it through `e.App` (`apis/record_crud.go:36`).
///
/// ```ignore
/// #[controller(module = "billing", prefix = "/api/billing")]
/// impl BillingRoutes {
///     #[get("/charges")]
///     async fn list(ctx: RouteContext) -> Result<Response, ApiError> { ... }
/// }
///
/// // Use it: the entries install through the same selector as hooks.
/// install_routes(&mut builder, BillingRoutes::routes(), &Selector::module("billing"));
/// ```
///
/// The annotated `impl` block is emitted unchanged (so every method stays an
/// ordinary associated function, directly callable in a test), plus one
/// `routes()` associated function returning every entry with the prefix joined.
#[proc_macro_attribute]
pub fn controller(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match syn::parse::<ControllerArgs>(attr) {
        Ok(args) => args,
        Err(error) => return error.into_compile_error().into(),
    };
    let block = match syn::parse::<syn::ItemImpl>(item) {
        Ok(block) => block,
        Err(error) => return error.into_compile_error().into(),
    };
    match expand_controller(args, block) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

/// How one controller parameter gets its value.
enum ParamSource {
    /// `#[body]` — the whole JSON body, deserialized into the parameter type.
    Body,
    /// `#[param("name")]` — one path parameter, parsed from its `&str`.
    Path(LitStr),
    /// `#[query("name")]` — one query-string field.
    Query(LitStr),
}

/// One parameter that carries a source attribute.
struct SourcedParam {
    source: ParamSource,
    /// The original parameter, with its attribute stripped.
    param: syn::PatType,
}

/// Collects `#[body]` / `#[param(..)]` / `#[query(..)]` from a method's
/// parameters.
///
/// Returns `Ok(None)` when the method carries none, which is the common case:
/// such a method already has the shape axum wants and must stay untouched.
fn collect_sourced_params(signature: &syn::Signature) -> syn::Result<Option<Vec<SourcedParam>>> {
    let mut found = Vec::new();
    for input in &signature.inputs {
        let syn::FnArg::Typed(pat_type) = input else {
            continue;
        };
        let mut source: Option<ParamSource> = None;
        for attribute in &pat_type.attrs {
            let Some(ident) = attribute.path().get_ident() else {
                continue;
            };
            let parsed = match ident.to_string().as_str() {
                "body" => {
                    if !matches!(attribute.meta, syn::Meta::Path(_)) {
                        return Err(syn::Error::new_spanned(
                            attribute,
                            "`#[body]` takes no arguments",
                        ));
                    }
                    Some(ParamSource::Body)
                }
                "param" => Some(ParamSource::Path(attribute.parse_args()?)),
                "query" => Some(ParamSource::Query(attribute.parse_args()?)),
                _ => None,
            };
            if let Some(parsed) = parsed {
                if source.is_some() {
                    return Err(syn::Error::new_spanned(
                        attribute,
                        "a controller parameter takes exactly one of \
                         `#[body]`, `#[param(..)]` or `#[query(..)]`",
                    ));
                }
                source = Some(parsed);
            }
        }
        if let Some(source) = source {
            let mut cleaned = pat_type.clone();
            cleaned.attrs.retain(|attribute| {
                attribute.path().get_ident().is_none_or(|ident| {
                    !matches!(ident.to_string().as_str(), "body" | "param" | "query")
                })
            });
            found.push(SourcedParam {
                source,
                param: cleaned,
            });
        }
    }
    Ok((!found.is_empty()).then_some(found))
}

/// Whether a type is written as `Option<..>` or `std::option::Option<..>`.
///
/// Syntactic on purpose: the macro sees tokens, not resolved types. A type
/// alias for an option would take the `required` branch and 400 on absence —
/// a limitation worth stating rather than hiding.
fn is_option_type(ty: &syn::Type) -> bool {
    let syn::Type::Path(path) = ty else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "Option")
}

/// Emits the wrapper handler for a method that carries parameter attributes.
///
/// The wrapper is an `async fn` taking `RouteContext`, so it satisfies axum's
/// `Handler` bound exactly like a hand-written handler does. It builds each
/// argument from the context and returns whatever the method returns.
fn parameter_wrapper(
    self_ty: &syn::Path,
    function: &syn::ImplItemFn,
) -> syn::Result<Option<TokenStream2>> {
    let Some(params) = collect_sourced_params(&function.sig)? else {
        return Ok(None);
    };
    if !matches!(function.sig.output, syn::ReturnType::Type(..)) {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "a controller method must return a `Result`; \
             its return type is the response",
        ));
    }

    let function_name = &function.sig.ident;
    let wrapper_ident = Ident::new(
        &format!("__{}_wrapped", function_name),
        function_name.span(),
    );

    let mut argument_exprs = Vec::new();
    for sourced in &params {
        let pattern = &sourced.param.pat;
        let ty = &sourced.param.ty;
        let expr = match &sourced.source {
            ParamSource::Body => quote! {
                {
                    let value: #ty = __ferrobase_ctx.json().await?;
                    value
                }
            },
            ParamSource::Path(name) => quote! {
                {
                    let __raw = __ferrobase_ctx.param(#name)?;
                    ::std::str::FromStr::from_str(__raw)
                        .map_err(|_| ::ferrobase_api::error::ApiError::bad_request(
                            ::std::format!("invalid path parameter `{}`", #name),
                        ))?
                }
            },
            ParamSource::Query(name) => {
                // A missing query parameter is a 400 for a required type and
                // `None` for `Option<T>` — the two cases the caller actually
                // writes. `Option<T>` is detected syntactically because the
                // macro cannot resolve type aliases.
                if is_option_type(ty) {
                    quote! {
                        {
                            let __raw = __ferrobase_ctx.query::<::std::collections::HashMap<
                                ::std::string::String,
                                ::std::string::String,
                            >>()?;
                            match __raw.get(#name) {
                                ::std::option::Option::Some(__text) => {
                                    ::std::option::Option::Some(
                                        ::std::str::FromStr::from_str(__text).map_err(|_| {
                                            ::ferrobase_api::error::ApiError::bad_request(
                                                ::std::format!(
                                                    "invalid query parameter `{}`", #name
                                                ),
                                            )
                                        })?,
                                    )
                                }
                                ::std::option::Option::None => ::std::option::Option::None,
                            }
                        }
                    }
                } else {
                    quote! {
                        {
                            let __raw = __ferrobase_ctx.query::<::std::collections::HashMap<
                                ::std::string::String,
                                ::std::string::String,
                            >>()?;
                            match __raw.get(#name) {
                                ::std::option::Option::Some(__text) => {
                                    ::std::str::FromStr::from_str(__text).map_err(|_| {
                                        ::ferrobase_api::error::ApiError::bad_request(
                                            ::std::format!(
                                                "invalid query parameter `{}`", #name
                                            ),
                                        )
                                    })?
                                }
                                ::std::option::Option::None => {
                                    return ::std::result::Result::Err(
                                        ::ferrobase_api::error::ApiError::bad_request(
                                            ::std::format!(
                                                "missing query parameter `{}`", #name
                                            ),
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        };
        // `$pattern: $ty = expr` keeps the user's own pattern (e.g. `mut x`).
        argument_exprs.push(quote! { let #pattern: #ty = #expr; });
    }

    // Arguments are bound to the user's patterns above, then the call passes
    // those same patterns positionally.
    let call_args = params.iter().map(|sourced| {
        let pattern = &sourced.param.pat;
        quote! { #pattern }
    });

    Ok(Some(quote! {
        {
            #[allow(non_snake_case)]
            async fn #wrapper_ident(
                mut __ferrobase_ctx: ::ferrobase_api::server::RouteContext,
            ) -> ::std::result::Result<
                ::ferrobase_api::server::Response,
                ::ferrobase_api::error::ApiError,
            > {
                #(#argument_exprs)*
                #self_ty::#function_name(#(#call_args),*).await
            }
            #wrapper_ident
        }
    }))
}

fn expand_controller(args: ControllerArgs, block: syn::ItemImpl) -> syn::Result<TokenStream2> {
    let self_ty = match &*block.self_ty {
        syn::Type::Path(path) => path.path.clone(),
        other => {
            return Err(syn::Error::new_spanned(
                other,
                "`#[controller]` needs a plain type",
            ));
        }
    };
    let type_name = self_ty
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default();

    let module = &args.module;
    let prefix = &args.prefix;

    let mut routes = Vec::new();
    for member in &block.items {
        let syn::ImplItem::Fn(function) = member else {
            continue;
        };
        for attribute in &function.attrs {
            let Some(ident) = attribute.path().get_ident() else {
                continue;
            };
            let method = ident.to_string();
            if !matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                continue;
            }
            let path: LitStr = attribute.parse_args()?;
            let method_upper = method.to_uppercase();
            let method_call = Ident::new(&method, ident.span());
            let function_name = &function.sig.ident;
            // Only methods without `self` are HTTP handlers: the handler is a
            // free-shaped associated function, matching PocketBase's free
            // function handlers.
            if function.sig.receiver().is_some() {
                return Err(syn::Error::new_spanned(
                    &function.sig,
                    "controller methods must not take `self`: a group is a prefix, \
                     not an instance — reach the app through the request context",
                ));
            }
            let handler_name = LitStr::new(
                &format!("{type_name}::{function_name}"),
                function_name.span(),
            );

            // A method whose parameters carry `#[body]` / `#[param(..)]` /
            // `#[query(..)]` cannot be an axum handler directly: axum handlers
            // take extractors, not already-parsed values. The macro emits a
            // wrapper that pulls each value out of the `RouteContext`, then
            // calls the method the way the user wrote it.
            let handler_expr = match parameter_wrapper(&self_ty, function)? {
                Some(wrapper) => wrapper,
                None => quote! { #self_ty::#function_name },
            };
            routes.push(quote! {
                ::ferrobase_api::route_decl::RouteEntry {
                    module: #module,
                    method: ::std::string::String::from(#method_upper),
                    path: ::ferrobase_api::server::join_paths(#prefix, #path),
                    handler: #handler_name,
                    spec: ::ferrobase_api::server::RouteSpec::#method_call(
                        ::ferrobase_api::server::join_paths(#prefix, #path),
                        #handler_expr,
                    ),
                }
            });
        }
    }

    if routes.is_empty() {
        return Err(syn::Error::new_spanned(
            &block,
            "`#[controller]` needs at least one method carrying \
             `#[get(\"/path\")]`, `#[post(...)]`, `#[put(...)]`, \
             `#[patch(...)]` or `#[delete(...)]`",
        ));
    }

    // Strip the route attributes so `#[get]` etc. need not exist as real
    // macros, and strip the parameter attributes so `#[body]` etc. need not
    // either — they are syntax the outer macro consumes, not attributes the
    // compiler should resolve.
    let mut cleaned = block;
    for member in &mut cleaned.items {
        if let syn::ImplItem::Fn(function) = member {
            function.attrs.retain(|attribute| {
                attribute.path().get_ident().is_none_or(|ident| {
                    !matches!(
                        ident.to_string().as_str(),
                        "get" | "post" | "put" | "patch" | "delete"
                    )
                })
            });
            for input in &mut function.sig.inputs {
                if let syn::FnArg::Typed(pat_type) = input {
                    pat_type.attrs.retain(|attribute| {
                        attribute.path().get_ident().is_none_or(|ident| {
                            !matches!(ident.to_string().as_str(), "body" | "param" | "query")
                        })
                    });
                }
            }
        }
    }

    // `routes()` is an associated function so callers write
    // `BillingRoutes::routes()` and the entries stay tied to their type.
    let routes_impl = quote! {
        impl #self_ty {
            /// Route entries declared on this group, prefix already joined.
            #[must_use]
            pub fn routes() -> ::std::vec::Vec<
                ::ferrobase_api::route_decl::RouteEntry,
            > {
                ::std::vec![#(#routes),*]
            }
        }
    };

    Ok(quote! {
        #cleaned
        #routes_impl
    })
}

/// Parsed `#[middleware(...)]` arguments.
struct MiddlewareArgs {
    module: LitStr,
}

impl Parse for MiddlewareArgs {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut module: Option<LitStr> = None;
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "module" => module = Some(input.parse()?),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("unknown `#[middleware]` argument `{other}`; expected module"),
                    ));
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }
        Ok(Self {
            module: module.ok_or_else(|| {
                syn::Error::new(
                    Span::call_site(),
                    "`#[middleware]` requires `module = \"...\"`: it selects the \
                     middleware at install time, so it must be explicit",
                )
            })?,
        })
    }
}

/// Declares a global (root) request middleware.
///
/// This is PocketBase's `ServeEvent.Router.BindFunc` — a function that runs on
/// **every** request, wraps the downstream call, and may inspect or rewrite the
/// response. `RouteTable::bind_func` already provides the capability; this
/// macro adds the declaration and module grouping so a middleware installs
/// with the same `Selector` as hooks and routes.
///
/// ```ignore
/// #[middleware(module = "ops")]
/// async fn timing(event: RouteEvent) -> Response {
///     let started = Instant::now();
///     let response = event.next().await;
///     // ... inspect or rewrite
///     response
/// }
///
/// // Use it:
/// install_middlewares(
///     builder.route_table(),
///     &[&METRICS_MIDDLEWARE],
///     &Selector::module("ops"),
/// );
/// ```
///
/// # Why a function and not `Middleware<E>`
///
/// `Middleware<E>` from `hook_ctx` treats the event as a typed hook chain. A
/// root request middleware wraps an axum request/response instead, so it takes
/// `RouteEvent` — the type that actually carries the continuation. Reusing the
/// hook trait here would need a fake event type and a conversion layer for no
/// benefit.
#[proc_macro_attribute]
pub fn middleware(attr: TokenStream, item: TokenStream) -> TokenStream {
    let args = match syn::parse::<MiddlewareArgs>(attr) {
        Ok(args) => args,
        Err(error) => return error.into_compile_error().into(),
    };
    let function = match syn::parse::<syn::ItemFn>(item) {
        Ok(function) => function,
        Err(error) => return error.into_compile_error().into(),
    };
    match expand_middleware(args, function) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_middleware(args: MiddlewareArgs, function: syn::ItemFn) -> syn::Result<TokenStream2> {
    if function.sig.asyncness.is_none() {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[middleware]` must be applied to an `async fn`",
        ));
    }
    if function.sig.receiver().is_some() {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[middleware]` must be applied to a free function, not a method",
        ));
    }
    if function.sig.inputs.len() != 1 {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "a middleware takes exactly one `RouteEvent` parameter",
        ));
    }

    let module = &args.module;
    let function_name = &function.sig.ident;
    let decl_ident = Ident::new(
        &format!(
            "{}_MIDDLEWARE",
            shouty_snake_case(&function_name.to_string())
        ),
        function_name.span(),
    );
    let module_lit = LitStr::new(module.value().as_str(), module.span());

    Ok(quote! {
        #function

        /// This middleware's declaration: module plus the function to register.
        #[allow(non_snake_case, dead_code)]
        pub const #decl_ident: ::ferrobase_api::middleware_decl::MiddlewareDecl =
            ::ferrobase_api::middleware_decl::MiddlewareDecl {
                module: #module_lit,
                name: ::std::stringify!(#function_name),
                install: |table| {
                    table.bind_func(#function_name);
                },
            };
    })
}
