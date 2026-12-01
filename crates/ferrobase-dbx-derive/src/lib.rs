//! Derive macros for [`ferrobase_dbx`](https://docs.rs/ferrobase-dbx).
//!
//! `#[derive(Model)]` generates a `ferrobase_dbx::Model` implementation from
//! explicit attributes and, as a convenience, a `ferrobase_dbx::FromRow`
//! implementation so the same struct works with the regular scan helpers
//! (`SelectQuery::one`, `SelectQuery::all`, `Query::one`, ...).
//!
//! This is a compile-time expansion only: there is no runtime reflection and no
//! schema inference. The table name is always explicit; column names come from
//! the Rust field names unless overridden.
//!
//! # Container attributes
//!
//! ```text
//! #[dbx(table = "posts", primary_key = "id")]
//! ```
//!
//! - `table` (required): database table the model maps to.
//! - `primary_key` (optional, default `"id"`): column returned by
//!   `ferrobase_dbx::Model::primary_key`.
//!
//! # Field attributes
//!
//! ```text
//! #[dbx(rename = "headline")] title: String,
//! #[dbx(skip)] cache: Option<String>,
//! ```
//!
//! - `rename`: use this column name instead of the Rust field name.
//! - `skip`: exclude the field from `ferrobase_dbx::Model::db_export` and
//!   `ferrobase_dbx::Model::db_load`. The generated `FromRow` fills skipped
//!   fields with [`Default::default`], so their type must implement `Default`.
//!
//! Only structs with named fields and no generics are supported. Because
//! `#[derive(Model)]` also generates `FromRow`, do not implement `FromRow`
//! manually for the same type.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    Attribute, Data, DeriveInput, Field, Fields, Ident, LitStr, ext::IdentExt, parse_macro_input,
};

/// Derive `ferrobase_dbx::Model` and `ferrobase_dbx::FromRow`.
///
/// The attributes are documented in the [crate docs](self).
#[proc_macro_derive(Model, attributes(dbx))]
pub fn derive_model(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_model(&input) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

fn expand_model(input: &DeriveInput) -> syn::Result<TokenStream2> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`Model` cannot be derived for generic types; use a concrete model struct",
        ));
    }

    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) => &fields.named,
            Fields::Unnamed(_) | Fields::Unit => {
                return Err(syn::Error::new_spanned(
                    &input.ident,
                    "`Model` can only be derived for structs with named fields",
                ));
            }
        },
        Data::Enum(_) | Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "`Model` can only be derived for structs with named fields",
            ));
        }
    };

    let container = ContainerAttrs::parse(&input.attrs)?;
    let specs = fields
        .iter()
        .map(FieldSpec::parse)
        .collect::<syn::Result<Vec<_>>>()?;

    let mut seen: Vec<(&str, &Ident)> = Vec::with_capacity(specs.len());
    for spec in &specs {
        if spec.skip {
            continue;
        }
        if let Some((_, previous)) = seen.iter().find(|(column, _)| *column == spec.column) {
            return Err(syn::Error::new_spanned(
                &spec.ident,
                format!(
                    "duplicate dbx column `{}` (already used by field `{previous}`)",
                    spec.column
                ),
            ));
        }
        seen.push((&spec.column, &spec.ident));
    }

    let ident = &input.ident;
    let table = &container.table;
    let primary_key = &container.primary_key;

    let columns: Vec<&str> = specs
        .iter()
        .filter(|spec| !spec.skip)
        .map(|spec| spec.column.as_str())
        .collect();
    let idents: Vec<&Ident> = specs
        .iter()
        .filter(|spec| !spec.skip)
        .map(|spec| &spec.ident)
        .collect();
    let skipped: Vec<&Ident> = specs
        .iter()
        .filter(|spec| spec.skip)
        .map(|spec| &spec.ident)
        .collect();

    // Each `quote!` repetition consumes its iterator, so every block gets its
    // own copy of the (small) column/field lists.
    let export_columns = columns.clone();
    let export_idents = idents.clone();
    let load_columns = columns.clone();
    let load_idents = idents.clone();
    let from_row_columns = columns;
    let from_row_idents = idents;

    Ok(quote! {
        #[automatically_derived]
        impl ::ferrobase_dbx::Model for #ident {
            fn table_name(&self) -> &str {
                #table
            }

            fn primary_key(&self) -> ::std::string::String {
                ::std::string::String::from(#primary_key)
            }

            fn db_export(&self) -> ::ferrobase_dbx::Result<::ferrobase_dbx::Params> {
                let mut params = ::ferrobase_dbx::Params::new();
                #(
                    params.insert(
                        ::std::string::String::from(#export_columns),
                        ::ferrobase_dbx::ToValue::to_value(&self.#export_idents)?,
                    );
                )*
                Ok(params)
            }

            fn db_load(
                &mut self,
                row: &::ferrobase_dbx::Row,
            ) -> ::ferrobase_dbx::Result<()> {
                #(
                    self.#load_idents = ::ferrobase_dbx::FromValue::from_value(
                        row.require_named(#load_columns)?,
                    )?;
                )*
                Ok(())
            }
        }

        #[automatically_derived]
        impl ::ferrobase_dbx::FromRow for #ident {
            fn from_row(
                row: &::ferrobase_dbx::Row,
            ) -> ::ferrobase_dbx::Result<Self> {
                Ok(Self {
                    #(
                        #from_row_idents: ::ferrobase_dbx::FromValue::from_value(
                            row.require_named(#from_row_columns)?,
                        )?,
                    )*
                    #(
                        #skipped: ::core::default::Default::default(),
                    )*
                })
            }
        }
    })
}

#[derive(Debug)]
struct ContainerAttrs {
    table: String,
    primary_key: String,
}

impl ContainerAttrs {
    fn parse(attrs: &[Attribute]) -> syn::Result<Self> {
        let mut table: Option<String> = None;
        let mut primary_key: Option<String> = None;

        for attr in attrs {
            if !attr.path().is_ident("dbx") {
                continue;
            }
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("table") {
                    let value: LitStr = meta.value()?.parse()?;
                    if value.value().is_empty() {
                        return Err(meta.error("`table` must not be empty"));
                    }
                    if table.replace(value.value()).is_some() {
                        return Err(meta.error("duplicate `table` attribute"));
                    }
                    Ok(())
                } else if meta.path.is_ident("primary_key") {
                    let value: LitStr = meta.value()?.parse()?;
                    if value.value().is_empty() {
                        return Err(meta.error("`primary_key` must not be empty"));
                    }
                    if primary_key.replace(value.value()).is_some() {
                        return Err(meta.error("duplicate `primary_key` attribute"));
                    }
                    Ok(())
                } else {
                    Err(meta
                        .error("unsupported `dbx` attribute; expected `table` or `primary_key`"))
                }
            })?;
        }

        let table = table.ok_or_else(|| {
            syn::Error::new(
                proc_macro2::Span::call_site(),
                "`Model` requires an explicit `#[dbx(table = \"...\")]` attribute",
            )
        })?;
        Ok(Self {
            table,
            primary_key: primary_key.unwrap_or_else(|| "id".to_owned()),
        })
    }
}

#[derive(Debug)]
struct FieldSpec {
    ident: Ident,
    column: String,
    skip: bool,
}

impl FieldSpec {
    fn parse(field: &Field) -> syn::Result<Self> {
        let ident = field
            .ident
            .clone()
            .ok_or_else(|| syn::Error::new_spanned(field, "`Model` fields must have a name"))?;
        let mut rename: Option<String> = None;
        let mut skip = false;

        for attr in &field.attrs {
            if !attr.path().is_ident("dbx") {
                continue;
            }
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") {
                    if skip {
                        return Err(meta.error("duplicate `skip` attribute"));
                    }
                    skip = true;
                    Ok(())
                } else if meta.path.is_ident("rename") {
                    let value: LitStr = meta.value()?.parse()?;
                    if value.value().is_empty() {
                        return Err(meta.error("`rename` must not be empty"));
                    }
                    if rename.replace(value.value()).is_some() {
                        return Err(meta.error("duplicate `rename` attribute"));
                    }
                    Ok(())
                } else {
                    Err(meta
                        .error("unsupported `dbx` field attribute; expected `rename` or `skip`"))
                }
            })?;
        }

        if skip && rename.is_some() {
            return Err(syn::Error::new_spanned(
                &ident,
                "`skip` cannot be combined with `rename`",
            ));
        }

        Ok(Self {
            column: rename.unwrap_or_else(|| ident.unraw().to_string()),
            ident,
            skip,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn container_attributes_default_the_primary_key() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts")]
            struct Post {
                id: String,
            }
        };
        let attrs = ContainerAttrs::parse(&input.attrs).expect("container attributes");
        assert_eq!(attrs.table, "posts");
        assert_eq!(attrs.primary_key, "id");
    }

    #[test]
    fn container_attributes_parse_table_and_primary_key() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts", primary_key = "slug")]
            struct Post {
                id: String,
            }
        };
        let attrs = ContainerAttrs::parse(&input.attrs).expect("container attributes");
        assert_eq!(attrs.table, "posts");
        assert_eq!(attrs.primary_key, "slug");
    }

    #[test]
    fn missing_table_is_an_error() {
        let input: DeriveInput = parse_quote! {
            #[dbx(primary_key = "id")]
            struct Post {
                id: String,
            }
        };
        let error = ContainerAttrs::parse(&input.attrs).expect_err("table is required");
        assert!(error.to_string().contains("table"));
    }

    #[test]
    fn unknown_container_attribute_is_an_error() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts", index = "id")]
            struct Post {
                id: String,
            }
        };
        let error = ContainerAttrs::parse(&input.attrs).expect_err("unknown attribute");
        assert!(error.to_string().contains("unsupported"));
    }

    #[test]
    fn field_names_default_and_can_be_renamed_or_skipped() {
        let field: Field = parse_quote! {
            plain: String
        };
        let spec = FieldSpec::parse(&field).expect("plain field");
        assert_eq!(spec.column, "plain");
        assert!(!spec.skip);

        let field: Field = parse_quote! {
            #[dbx(rename = "headline")]
            title: String
        };
        let spec = FieldSpec::parse(&field).expect("renamed field");
        assert_eq!(spec.column, "headline");

        let field: Field = parse_quote! {
            #[dbx(skip)]
            cache: Option<String>
        };
        let spec = FieldSpec::parse(&field).expect("skipped field");
        assert!(spec.skip);
    }

    #[test]
    fn rename_and_skip_together_are_an_error() {
        let field: Field = parse_quote! {
            #[dbx(rename = "headline", skip)]
            title: String
        };
        let error = FieldSpec::parse(&field).expect_err("rename + skip");
        assert!(error.to_string().contains("cannot be combined"));
    }

    #[test]
    fn expansion_names_both_impls() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts", primary_key = "id")]
            struct Post {
                #[dbx(rename = "headline")]
                title: String,
            }
        };
        let tokens = expand_model(&input).expect("expand").to_string();
        assert!(tokens.contains(":: ferrobase_dbx :: Model for Post"));
        assert!(tokens.contains(":: ferrobase_dbx :: FromRow for Post"));
        assert!(tokens.contains("\"posts\""));
        assert!(tokens.contains("\"headline\""));
        assert!(tokens.contains("\"id\""));
    }

    #[test]
    fn duplicate_columns_are_an_error() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts")]
            struct Post {
                #[dbx(rename = "same")]
                first: String,
                #[dbx(rename = "same")]
                second: String,
            }
        };
        let error = expand_model(&input).expect_err("duplicate columns");
        assert!(error.to_string().contains("duplicate dbx column `same`"));
    }

    #[test]
    fn tuple_structs_are_rejected() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts")]
            struct Post(String, i64);
        };
        let error = expand_model(&input).expect_err("tuple struct");
        assert!(error.to_string().contains("named fields"));
    }

    #[test]
    fn generic_models_are_rejected() {
        let input: DeriveInput = parse_quote! {
            #[dbx(table = "posts")]
            struct Post<T> {
                value: T,
            }
        };
        let error = expand_model(&input).expect_err("generic model");
        assert!(error.to_string().contains("generic"));
    }
}
