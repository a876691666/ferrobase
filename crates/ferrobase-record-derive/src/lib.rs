//! Derive a typed projection over [`ferrobase_record::Record`].
//!
//! `#[derive(RecordProxy)]` generates the same `TableName`/`RecordProxy`
//! implementations a hand-written projection needs, plus a typed
//! `from_record` constructor and an `apply_to_record` snapshot writer. There is
//! no runtime reflection and no schema inference: the collection table and
//! PocketBase field names are explicit attributes.
//!
//! ```ignore
//! #[derive(RecordProxy)]
//! #[pb(collection = "pbc_posts")]
//! struct Post {
//!     #[pb(record)]
//!     record: Record,
//!     #[pb(field = "title")]
//!     title: String,
//!     #[pb(field = "views")]
//!     views: i64,
//!     #[pb(field = "tags")]
//!     tags: Vec<String>,
//! }
//! ```
//!
//! Supported projected types: `String`, `bool`, `i64`, `f64`,
//! `Vec<String>`, `serde_json::Value`, `chrono::DateTime<chrono::Utc>`, and
//! `Option<T>` of `String`, `bool`, `i64`, `f64`, `Value`, or
//! `DateTime<Utc>`.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    Attribute, Data, DeriveInput, Field, Fields, GenericArgument, Ident, LitStr, PathArguments,
    Type, parse_macro_input,
};

/// Derive `ferrobase_record::RecordProxy` plus typed helpers.
#[proc_macro_derive(RecordProxy, attributes(pb))]
pub fn derive_record_proxy(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    expand(&input)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(input: &DeriveInput) -> syn::Result<TokenStream2> {
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "`RecordProxy` cannot be derived for generic types",
        ));
    }
    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) => fields,
            Fields::Unnamed(_) | Fields::Unit => {
                return Err(syn::Error::new_spanned(
                    &input.ident,
                    "`RecordProxy` requires a struct with named fields",
                ));
            }
        },
        Data::Enum(_) | Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "`RecordProxy` can only be derived for structs",
            ));
        }
    };

    let collection = parse_container(&input.attrs)?;
    let mut record_seen = false;
    let mut specs = Vec::new();
    for field in &fields.named {
        if is_record_field(&field.attrs)? {
            if record_seen {
                return Err(syn::Error::new_spanned(
                    field,
                    "exactly one `#[pb(record)]` field is allowed",
                ));
            }
            record_seen = true;
            continue;
        }
        specs.push(FieldSpec::parse(field)?);
    }
    if !record_seen {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "`RecordProxy` requires one field marked with `#[pb(record)]`",
        ));
    }

    let name = &input.ident;
    let table = &collection;
    let mut lets = Vec::new();
    let mut writes = Vec::new();
    let mut field_names = Vec::new();
    for spec in &specs {
        let field_ident = &spec.ident;
        let ty = &spec.ty;
        field_names.push(field_ident);
        if spec.skip {
            lets.push(quote! {
                let #field_ident: #ty = ::core::default::Default::default();
            });
            continue;
        }
        let read = read_expr(ty, &spec.field)?;
        lets.push(quote! { let #field_ident: #ty = #read; });
        writes.push(write_expr(ty, field_ident, &spec.field)?);
    }

    Ok(quote! {
        impl ::ferrobase_record::TableName for #name {
            fn table_name(&self) -> &str {
                #table
            }
        }

        impl ::ferrobase_record::RecordProxy for #name {
            fn proxy_record(&self) -> &::ferrobase_record::Record {
                &self.record
            }

            fn proxy_record_mut(&mut self) -> &mut ::ferrobase_record::Record {
                &mut self.record
            }

            fn set_proxy_record(
                &mut self,
                record: ::ferrobase_record::Record,
            ) -> ::core::result::Result<(), ::ferrobase_record::ProxyError> {
                let actual = record.collection().table_name();
                if actual != #table {
                    return ::core::result::Result::Err(
                        ::ferrobase_record::ProxyError::TableMismatch {
                            expected: #table.to_owned(),
                            actual: actual.to_owned(),
                        },
                    );
                }
                self.record = record;
                ::core::result::Result::Ok(())
            }
        }

        impl #name {
            /// Builds this projection from a record of `#table`.
            ///
            /// # Errors
            ///
            /// Returns [`ferrobase_record::ProxyError::TableMismatch`] for a
            /// record from another collection, or when a datetime field cannot
            /// be parsed.
            pub fn from_record(
                record: ::ferrobase_record::Record,
            ) -> ::core::result::Result<Self, ::ferrobase_record::ProxyError> {
                let actual = record.collection().table_name();
                if actual != #table {
                    return ::core::result::Result::Err(
                        ::ferrobase_record::ProxyError::TableMismatch {
                            expected: #table.to_owned(),
                            actual: actual.to_owned(),
                        },
                    );
                }
                #(#lets)*
                ::core::result::Result::Ok(Self {
                    record,
                    #(#field_names: #field_names,)*
                })
            }

            /// Writes the current typed values to the embedded record.
            ///
            /// Direct mutations made through `proxy_record_mut` are not copied
            /// back into the typed fields; this method deliberately writes only
            /// the generated field snapshot.
            pub fn apply_to_record(&mut self) {
                #(#writes)*
            }
        }
    })
}

fn parse_container(attrs: &[Attribute]) -> syn::Result<String> {
    let mut collection = None;
    for attr in attrs {
        if !attr.path().is_ident("pb") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("collection") || meta.path.is_ident("table") {
                collection = Some(meta.value()?.parse::<LitStr>()?.value());
                return Ok(());
            }
            Err(meta.error("unsupported `pb` container attribute"))
        })?;
    }
    collection.ok_or_else(|| {
        syn::Error::new(
            proc_macro2::Span::call_site(),
            "`RecordProxy` requires `#[pb(collection = \"...\")]`",
        )
    })
}

fn is_record_field(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut found = false;
    for attr in attrs {
        if !attr.path().is_ident("pb") {
            continue;
        }
        if let Ok(ident) = attr.parse_args::<Ident>()
            && ident == "record"
        {
            found = true;
        }
    }
    Ok(found)
}

struct FieldSpec {
    ident: Ident,
    field: String,
    ty: Type,
    skip: bool,
}

impl FieldSpec {
    fn parse(field: &Field) -> syn::Result<Self> {
        let ident = field.ident.clone().expect("named field");
        let mut field_name = ident.to_string();
        let mut skip = false;
        for attr in &field.attrs {
            if !attr.path().is_ident("pb") {
                continue;
            }
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") {
                    skip = true;
                    return Ok(());
                }
                if meta.path.is_ident("field") || meta.path.is_ident("rename") {
                    field_name = meta.value()?.parse::<LitStr>()?.value();
                    return Ok(());
                }
                Err(meta.error("unsupported `pb` field attribute"))
            })?;
        }
        Ok(Self {
            ident,
            field: field_name,
            ty: field.ty.clone(),
            skip,
        })
    }
}

#[derive(Clone)]
enum Shape {
    String,
    Bool,
    I64,
    F64,
    VecString,
    Value,
    DateTime,
    Option(Box<Shape>),
}

fn shape(ty: &Type) -> syn::Result<Shape> {
    let Type::Path(path) = ty else {
        return Err(unsupported(ty));
    };
    let segment = path.path.segments.last().ok_or_else(|| unsupported(ty))?;
    let args: Vec<&GenericArgument> = match &segment.arguments {
        PathArguments::None => Vec::new(),
        PathArguments::AngleBracketed(args) => args.args.iter().collect(),
        PathArguments::Parenthesized(_) => Vec::new(),
    };
    match segment.ident.to_string().as_str() {
        "String" | "str" => Ok(Shape::String),
        "bool" => Ok(Shape::Bool),
        "i64" => Ok(Shape::I64),
        "f64" => Ok(Shape::F64),
        "Value" => Ok(Shape::Value),
        "DateTime" => Ok(Shape::DateTime),
        "Vec" => match args.first() {
            Some(GenericArgument::Type(inner)) if matches!(shape(inner)?, Shape::String) => {
                Ok(Shape::VecString)
            }
            _ => Err(syn::Error::new_spanned(
                ty,
                "only `Vec<String>` is supported by `RecordProxy`",
            )),
        },
        "Option" => match args.first() {
            Some(GenericArgument::Type(inner)) => Ok(Shape::Option(Box::new(shape(inner)?))),
            _ => Err(syn::Error::new_spanned(
                ty,
                "`Option` requires an inner type",
            )),
        },
        _ => Err(unsupported(ty)),
    }
}

fn unsupported(ty: &Type) -> syn::Error {
    syn::Error::new_spanned(
        ty,
        "unsupported `RecordProxy` type; use String, bool, i64, f64, Vec<String>, Value, DateTime<Utc>, or Option of those",
    )
}

fn read_expr(ty: &Type, field: &str) -> syn::Result<TokenStream2> {
    match shape(ty)? {
        Shape::String => Ok(quote! { record.get_str(#field) }),
        Shape::Bool => Ok(quote! { record.get_bool(#field) }),
        Shape::I64 => Ok(quote! { record.get_i64(#field) }),
        Shape::F64 => Ok(quote! { record.get_f64(#field) }),
        Shape::VecString => Ok(quote! { record.get_relation_ids(#field) }),
        Shape::Value => Ok(quote! { record.get(#field) }),
        Shape::DateTime => Ok(quote! {
            record.get_datetime(#field).ok_or_else(|| {
                ::ferrobase_record::ProxyError::Record(
                    ::ferrobase_record::RecordError::InvalidValue {
                        field: #field.to_owned(),
                        message: "missing or invalid datetime".to_owned(),
                    },
                )
            })?
        }),
        Shape::Option(inner) => {
            let inner_ty = inner_shape_type(*inner.clone())?;
            let base = read_expr(&inner_ty, field)?;
            let empty = match *inner {
                Shape::String | Shape::VecString => quote! { value.is_empty() },
                Shape::Value => quote! { value.is_null() },
                Shape::Bool => quote! { false },
                Shape::I64 => quote! { value == 0 },
                Shape::F64 => quote! { value == 0.0 },
                Shape::DateTime => quote! { false },
                Shape::Option(_) => {
                    return Err(syn::Error::new_spanned(
                        ty,
                        "nested `Option` is not supported by `RecordProxy`",
                    ));
                }
            };
            Ok(quote! {
                {
                    let value = #base;
                    if #empty {
                        ::core::option::Option::None
                    } else {
                        ::core::option::Option::Some(value)
                    }
                }
            })
        }
    }
}

fn write_expr(ty: &Type, ident: &Ident, field: &str) -> syn::Result<TokenStream2> {
    match shape(ty)? {
        Shape::String | Shape::Value => {
            Ok(quote! { self.record.set(#field, self.#ident.clone()); })
        }
        Shape::Bool | Shape::I64 | Shape::F64 => {
            Ok(quote! { self.record.set(#field, self.#ident); })
        }
        Shape::VecString => Ok(quote! {
            self.record.set(
                #field,
                ::ferrobase_record::serde_json::Value::Array(
                    self.#ident
                        .iter()
                        .cloned()
                        .map(::ferrobase_record::serde_json::Value::String)
                        .collect(),
                ),
            );
        }),
        Shape::DateTime => Ok(quote! { self.record.set(#field, self.#ident.to_rfc3339()); }),
        Shape::Option(inner) => {
            let some_body = match *inner {
                Shape::String | Shape::Value => {
                    quote! { self.record.set(#field, value.clone()); }
                }
                Shape::Bool | Shape::I64 | Shape::F64 => {
                    quote! { self.record.set(#field, *value); }
                }
                Shape::VecString => quote! {
                    self.record.set(
                        #field,
                        ::ferrobase_record::serde_json::Value::Array(
                            value
                                .iter()
                                .cloned()
                                .map(::ferrobase_record::serde_json::Value::String)
                                .collect(),
                        ),
                    );
                },
                Shape::DateTime => {
                    quote! { self.record.set(#field, value.to_rfc3339()); }
                }
                Shape::Option(_) => {
                    return Err(syn::Error::new_spanned(
                        ty,
                        "nested `Option` is not supported by `RecordProxy`",
                    ));
                }
            };
            Ok(quote! {
                match &self.#ident {
                    ::core::option::Option::Some(value) => { #some_body }
                    ::core::option::Option::None => {
                        self.record.set(#field, ::ferrobase_record::serde_json::Value::Null);
                    }
                }
            })
        }
    }
}

/// Reconstructs a `Type` for an inner shape (used only to read an optional
/// field). Datetimes keep their path; everything else is a plain identifier.
fn inner_shape_type(shape: Shape) -> syn::Result<Type> {
    let name = match shape {
        Shape::String => "String",
        Shape::Bool => "bool",
        Shape::I64 => "i64",
        Shape::F64 => "f64",
        Shape::VecString => "Vec<String>",
        Shape::Value => "serde_json::Value",
        Shape::DateTime => "chrono::DateTime<chrono::Utc>",
        Shape::Option(_) => {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                "nested `Option` is not supported by `RecordProxy`",
            ));
        }
    };
    syn::parse_str::<Type>(name)
}
