//! `#[derive(TptEntity)]` — table mapping, validation, audit, and query filter.
//!
//! Implemented against the runtime traits in `tpt-erp-entity`. The generated code
//! references the `tpt_erp_entity` crate, so the consumer must depend on it.
//!
//! ```ignore
//! #[derive(Debug, Clone, TptEntity, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
//! #[tpt_entity(table = "customers")]
//! struct Customer {
//!     #[id]
//!     id: Id<Customer>,
//!     #[validate(required, len(min = 1, max = 200), email)]
//!     email: String,
//!     #[validate(range(min = 0, max = 120))]
//!     age: i32,
//!     #[audit]
//!     #[serde(default)]
//!     created_at: DateTime<Utc>,
//!     #[audit]
//!     #[serde(default)]
//!     updated_at: DateTime<Utc>,
//!     #[audit]
//!     created_by: Option<String>,
//!     #[audit]
//!     updated_by: Option<String>,
//! }
//! ```

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Field, Ident, LitInt, LitStr, Result, Type};

/// What kind of extra filter to generate for a field, in addition to the always-present
/// equality filter.
enum FilterKind {
    /// `String`/`str`/`Cow` — substring (`*_contains`) and prefix (`*_prefix`).
    String,
    /// Numeric/date types — range (`*_min` / `*_max`).
    Range,
    /// Everything else — equality only.
    Eq,
}

/// Classify a field type so we only emit filters whose comparison operators the type
/// actually supports (e.g. we must not generate range filters for an enum that does not
/// implement `PartialOrd`).
fn classify_filter(ty: &Type) -> FilterKind {
    if let Type::Path(p) = ty
        && let Some(seg) = p.path.segments.last()
    {
        let name = seg.ident.to_string();
        if matches!(name.as_str(), "String" | "str" | "Cow") {
            return FilterKind::String;
        }
        if matches!(
            name.as_str(),
            "i8" | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "f32"
                | "f64"
                | "Decimal"
                | "DateTime"
                | "NaiveDate"
                | "NaiveDateTime"
                | "Date"
                | "Time"
        ) {
            return FilterKind::Range;
        }
    }
    FilterKind::Eq
}

/// How a filter on a field can run in SQL. Each kind is a type whose JSON form compares the same way
/// as its Rust value. Everything else stays in Rust, because pushing it down could return different
/// rows: `Decimal` may serialize as `"1.50"` and `"1.5"` (equal in Rust, different JSON), and
/// `DateTime` strings do not sort lexically.
#[derive(Clone, Copy)]
enum Pushdown {
    Int,
    Bool,
    Text,
    Date,
}

fn pushdown_kind(ty: &Type) -> Option<Pushdown> {
    let Type::Path(p) = ty else { return None };
    if p.qself.is_some() {
        return None;
    }
    let seg = p.path.segments.last()?;
    if !matches!(seg.arguments, syn::PathArguments::None) {
        return None;
    }
    match seg.ident.to_string().as_str() {
        "String" => Some(Pushdown::Text),
        "bool" => Some(Pushdown::Bool),
        "NaiveDate" => Some(Pushdown::Date),
        "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => Some(Pushdown::Int),
        _ => None,
    }
}

/// Whether serde renames anything here. A renamed field's JSON key is not its identifier, so a
/// SQL predicate on that key would silently match nothing. Such fields are never pushed down.
fn has_serde_rename(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|a| a.path().is_ident("serde") && quote!(#a).to_string().contains("rename"))
}

use crate::util::to_snake_case;

/// A single `#[validate(...)]` directive attached to a field.
enum Validator {
    Required,
    Email,
    Len(usize, usize),
    Range(i128, i128),
}

/// Whether a field type is a `String`, an `Option<_>`, or something else.
#[derive(PartialEq, Eq)]
enum Kind {
    String,
    Option,
    Other,
}

fn kind_of(ty: &Type) -> Kind {
    if let Type::Path(p) = ty
        && let Some(seg) = p.path.segments.last()
    {
        return match seg.ident.to_string().as_str() {
            "String" => Kind::String,
            "Option" => Kind::Option,
            _ => Kind::Other,
        };
    }
    Kind::Other
}

/// Parse the validators on one field from its `#[validate(...)]` attributes.
fn field_validators(field: &Field) -> Result<Vec<Validator>> {
    let mut out = Vec::new();
    for attr in &field.attrs {
        if !attr.path().is_ident("validate") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("required") {
                out.push(Validator::Required);
                return Ok(());
            }
            if meta.path.is_ident("email") {
                out.push(Validator::Email);
                return Ok(());
            }
            if meta.path.is_ident("len") {
                let mut min = 0usize;
                let mut max = usize::MAX;
                meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("min") {
                        let v: LitInt = inner.value()?.parse()?;
                        min = v.base10_parse()?;
                    } else if inner.path.is_ident("max") {
                        let v: LitInt = inner.value()?.parse()?;
                        max = v.base10_parse()?;
                    }
                    Ok(())
                })?;
                out.push(Validator::Len(min, max));
                return Ok(());
            }
            if meta.path.is_ident("range") {
                let mut min = i128::MIN;
                let mut max = i128::MAX;
                meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("min") {
                        let v: LitInt = inner.value()?.parse()?;
                        min = v.base10_parse()?;
                    } else if inner.path.is_ident("max") {
                        let v: LitInt = inner.value()?.parse()?;
                        max = v.base10_parse()?;
                    }
                    Ok(())
                })?;
                out.push(Validator::Range(min, max));
                return Ok(());
            }
            Err(meta.error("unknown validator; expected required/email/len/range"))
        })?;
    }
    Ok(out)
}

fn is_id(field: &Field) -> bool {
    field.attrs.iter().any(|a| a.path().is_ident("id"))
}

fn is_audit(field: &Field) -> bool {
    field.attrs.iter().any(|a| a.path().is_ident("audit"))
}

/// The inner type of `Option<T>`, if `ty` is one.
fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(p) = ty else { return None };
    let seg = p.path.segments.last()?;
    if seg.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    match args.args.first()? {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

/// Map a field type to its OpenAPI `(type, format, required)`. Types without a safe mapping
/// stay unconstrained rather than being given a wrong schema.
fn openapi_type(ty: &Type) -> (Option<&'static str>, Option<&'static str>, bool) {
    if let Some(inner) = option_inner(ty) {
        let (json_type, format, _) = openapi_type(inner);
        return (json_type, format, false);
    }
    let name = match ty {
        Type::Path(p) => p
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default(),
        _ => String::new(),
    };
    match name.as_str() {
        "String" | "str" => (Some("string"), None, true),
        "bool" => (Some("boolean"), None, true),
        "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128"
        | "usize" => (Some("integer"), None, true),
        "f32" | "f64" => (Some("number"), None, true),
        "DateTime" => (Some("string"), Some("date-time"), true),
        "Id" => (Some("string"), None, true),
        _ => (None, None, true),
    }
}

/// A `Option<&'static str>` as a token expression.
fn opt_str_tokens(value: Option<&'static str>) -> TokenStream {
    match value {
        Some(s) => quote! { ::core::option::Option::Some(#s) },
        None => quote! { ::core::option::Option::None },
    }
}

/// Build the validation body for one field.
/// Integer primitive types that `range` supports.
fn is_integer_type(ty: &Type) -> bool {
    const INTS: &[&str] = &[
        "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64", "u128", "usize",
    ];
    matches!(ty, Type::Path(p) if p.path.segments.last().is_some_and(|s| INTS.contains(&s.ident.to_string().as_str())))
}

/// Build the validation body for one field.
///
/// A validator that does not apply to the field's type is a **compile error** at the field,
/// not a silently skipped check. Before, `email` on an `i32` or `required` on a `u32` was
/// ignored, so a developer could believe a field was validated when it was not.
fn validate_stmt(ident: &Ident, ty: &Type, validators: &[Validator]) -> Result<TokenStream> {
    let name = ident.to_string();
    let kind = kind_of(ty);
    let mut checks = Vec::new();
    for v in validators {
        match v {
            Validator::Required => match kind {
                Kind::String => checks.push(quote! {
                    if self.#ident.trim().is_empty() {
                        return ::core::result::Result::Err(
                            ::tpt_erp_entity::ValidationError::Required(#name));
                    }
                }),
                Kind::Option => checks.push(quote! {
                    if self.#ident.is_none() {
                        return ::core::result::Result::Err(
                            ::tpt_erp_entity::ValidationError::Required(#name));
                    }
                }),
                Kind::Other => {
                    return Err(syn::Error::new_spanned(
                        ident,
                        "`required` applies only to `String` or `Option<_>` fields",
                    ));
                }
            },
            Validator::Email => {
                if kind != Kind::String {
                    return Err(syn::Error::new_spanned(
                        ident,
                        "`email` applies only to `String` fields",
                    ));
                }
                checks.push(quote! {
                    if !::tpt_erp_entity::validation::is_plausible_email(&self.#ident) {
                        return ::core::result::Result::Err(
                            ::tpt_erp_entity::ValidationError::Email(#name));
                    }
                });
            }
            Validator::Len(min, max) => {
                if kind != Kind::String {
                    return Err(syn::Error::new_spanned(
                        ident,
                        "`len` applies only to `String` fields",
                    ));
                }
                let min = *min;
                let max = *max;
                // Count characters, not bytes: `len` is a user-facing length limit.
                checks.push(quote! {
                    {
                        let len = self.#ident.chars().count();
                        if len < #min || len > #max {
                            return ::core::result::Result::Err(
                                ::tpt_erp_entity::ValidationError::Length(#name, len, #min, #max));
                        }
                    }
                });
            }
            Validator::Range(min, max) => {
                if !is_integer_type(ty) {
                    return Err(syn::Error::new_spanned(
                        ident,
                        "`range` applies only to integer fields",
                    ));
                }
                let min = *min;
                let max = *max;
                let min_s = min.to_string();
                let max_s = max.to_string();
                // `try_from` instead of `as`: `as` wraps large `u128`/`usize` values into range.
                // A value that does not fit `i128` is out of range by definition.
                checks.push(quote! {
                    {
                        let converted = i128::try_from(self.#ident);
                        let in_range = matches!(converted, Ok(x) if (#min..=#max).contains(&x));
                        if !in_range {
                            let shown = match converted {
                                Ok(x) => x.to_string(),
                                Err(_) => self.#ident.to_string(),
                            };
                            return ::core::result::Result::Err(
                                ::tpt_erp_entity::ValidationError::Range(
                                    #name, shown, #min_s.to_string(), #max_s.to_string()));
                        }
                    }
                });
            }
        }
    }
    Ok(quote! { #(#checks)* })
}

pub(crate) fn derive(input: DeriveInput) -> Result<TokenStream> {
    let entity = &input.ident;
    let fields = match &input.data {
        Data::Struct(s) => &s.fields,
        _ => {
            return Err(syn::Error::new_spanned(
                &input,
                "TptEntity can only be derived for structs",
            ));
        }
    };
    let named = match fields {
        syn::Fields::Named(n) => &n.named,
        _ => {
            return Err(syn::Error::new_spanned(
                &input,
                "TptEntity requires named fields",
            ));
        }
    };

    // --- container attributes -------------------------------------------
    let mut table = None;
    let mut id_column = "id".to_string();
    for attr in &input.attrs {
        if attr.path().is_ident("tpt_entity") {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("table") {
                    let v: LitStr = meta.value()?.parse()?;
                    table = Some(v.value());
                    Ok(())
                } else if meta.path.is_ident("id_column") {
                    let v: LitStr = meta.value()?.parse()?;
                    id_column = v.value();
                    Ok(())
                } else {
                    Err(meta.error("unknown tpt_entity key; expected table/id_column"))
                }
            })?;
        }
    }
    let table = table.unwrap_or_else(|| to_snake_case(&entity.to_string()) + "s");

    // --- locate id + audit fields, build filter + validation -------------
    let mut id_field = None;
    let mut audit = std::collections::HashMap::new();
    let mut filter_fields = Vec::new();
    let mut validate_body = Vec::new();
    let mut apply_body = Vec::new();
    // Pagination is folded into the filter so a single top-level `Query`
    // (axum uses serde_html_form, which mishandles `#[serde(flatten)]`) can
    // carry both paging and filtering without flattening.
    let mut filter_decls: Vec<TokenStream> = vec![
        quote! { pub page: ::core::option::Option<u32> },
        quote! { pub per_page: ::core::option::Option<u32> },
    ];

    let mut openapi_entries: Vec<TokenStream> = Vec::new();
    // SQL pushdown state: guards that force the in-Rust path, and statements that add conditions.
    let struct_renames = has_serde_rename(&input.attrs);
    let mut sql_guards: Vec<TokenStream> = Vec::new();
    let mut sql_pushes: Vec<TokenStream> = Vec::new();

    for f in named {
        let ident = f.ident.as_ref().unwrap();
        let ty = &f.ty;
        let is_id = is_id(f);
        let is_audit = is_audit(f);

        // OpenAPI description of this field. Ids and audit columns are output-only, so they
        // are never list filters.
        {
            let (json_type, format, required) = openapi_type(ty);
            let name = ident.to_string();
            let json_type = opt_str_tokens(json_type);
            let format = opt_str_tokens(format);
            let filterable = !is_id && !is_audit;
            openapi_entries.push(quote! {
                ::tpt_erp_entity::openapi::OpenApiField {
                    name: #name,
                    json_type: #json_type,
                    format: #format,
                    required: #required,
                    filterable: #filterable,
                }
            });
        }

        if is_id {
            id_field = Some((ident.clone(), ty.clone()));
        }
        if is_audit {
            audit.insert(ident.to_string(), ident.clone());
        }

        // validation
        let validators = field_validators(f)?;
        if !validators.is_empty() {
            validate_body.push(validate_stmt(ident, ty, &validators)?);
        }

        // filter: every non-id, non-audit field becomes an optional filter column.
        // Equality is always available; string fields additionally get substring/prefix
        // filters and numeric/date fields get range (min/max) filters, so list/search
        // screens can do more than exact matches.
        if !is_id && !is_audit {
            filter_fields.push((ident.clone(), ty.clone()));
            apply_body.push(quote! {
                if let ::core::option::Option::Some(v) = &self.#ident {
                    if entity.#ident != *v { return false; }
                }
            });
            match classify_filter(ty) {
                FilterKind::String => {
                    let contains_ident =
                        syn::Ident::new(&format!("{}_contains", ident), ident.span());
                    let prefix_ident = syn::Ident::new(&format!("{}_prefix", ident), ident.span());
                    filter_decls.push(quote! { pub #contains_ident: ::core::option::Option<#ty> });
                    filter_decls.push(quote! { pub #prefix_ident: ::core::option::Option<#ty> });
                    apply_body.push(quote! {
                        if let ::core::option::Option::Some(v) = &self.#contains_ident {
                            if !entity.#ident.contains(v.as_str()) { return false; }
                        }
                    });
                    apply_body.push(quote! {
                        if let ::core::option::Option::Some(v) = &self.#prefix_ident {
                            if !entity.#ident.starts_with(v.as_str()) { return false; }
                        }
                    });
                }
                FilterKind::Range => {
                    let min_ident = syn::Ident::new(&format!("{}_min", ident), ident.span());
                    let max_ident = syn::Ident::new(&format!("{}_max", ident), ident.span());
                    filter_decls.push(quote! { pub #min_ident: ::core::option::Option<#ty> });
                    filter_decls.push(quote! { pub #max_ident: ::core::option::Option<#ty> });
                    apply_body.push(quote! {
                        if let ::core::option::Option::Some(v) = &self.#min_ident {
                            if entity.#ident.lt(v) { return false; }
                        }
                    });
                    apply_body.push(quote! {
                        if let ::core::option::Option::Some(v) = &self.#max_ident {
                            if entity.#ident.gt(v) { return false; }
                        }
                    });
                }
                FilterKind::Eq => {}
            }

            // Every filter field of this struct field, in the order the match above declared them.
            let mut filter_idents: Vec<Ident> = vec![ident.clone()];
            match classify_filter(ty) {
                FilterKind::String => {
                    filter_idents.push(Ident::new(&format!("{ident}_contains"), ident.span()));
                    filter_idents.push(Ident::new(&format!("{ident}_prefix"), ident.span()));
                }
                FilterKind::Range => {
                    filter_idents.push(Ident::new(&format!("{ident}_min"), ident.span()));
                    filter_idents.push(Ident::new(&format!("{ident}_max"), ident.span()));
                }
                FilterKind::Eq => {}
            }
            let key = ident.to_string();
            let pushdown = if struct_renames || has_serde_rename(&f.attrs) {
                None
            } else {
                pushdown_kind(ty)
            };
            match pushdown {
                Some(kind) => {
                    sql_pushes.push(quote! {
                        if let ::core::option::Option::Some(v) = &self.#ident {
                            out.push(::tpt_erp_entity::SqlCondition::JsonEq {
                                key: #key,
                                value: ::serde_json::to_value(v).ok()?,
                            });
                        }
                    });
                    match kind {
                        Pushdown::Bool => {}
                        Pushdown::Text => {
                            let (contains, prefix) = (&filter_idents[1], &filter_idents[2]);
                            sql_pushes.push(quote! {
                                if let ::core::option::Option::Some(v) = &self.#contains {
                                    out.push(::tpt_erp_entity::SqlCondition::TextContains {
                                        key: #key,
                                        needle: v.clone(),
                                    });
                                }
                            });
                            sql_pushes.push(quote! {
                                if let ::core::option::Option::Some(v) = &self.#prefix {
                                    out.push(::tpt_erp_entity::SqlCondition::TextPrefix {
                                        key: #key,
                                        prefix: v.clone(),
                                    });
                                }
                            });
                        }
                        Pushdown::Int => {
                            let (min, max) = (&filter_idents[1], &filter_idents[2]);
                            sql_pushes.push(quote! {
                                if let ::core::option::Option::Some(v) = &self.#min {
                                    out.push(::tpt_erp_entity::SqlCondition::JsonGe {
                                        key: #key,
                                        value: ::serde_json::to_value(v).ok()?,
                                    });
                                }
                            });
                            sql_pushes.push(quote! {
                                if let ::core::option::Option::Some(v) = &self.#max {
                                    out.push(::tpt_erp_entity::SqlCondition::JsonLe {
                                        key: #key,
                                        value: ::serde_json::to_value(v).ok()?,
                                    });
                                }
                            });
                        }
                        Pushdown::Date => {
                            let (min, max) = (&filter_idents[1], &filter_idents[2]);
                            sql_pushes.push(quote! {
                                if let ::core::option::Option::Some(v) = &self.#min {
                                    out.push(::tpt_erp_entity::SqlCondition::DateGe {
                                        key: #key,
                                        value: v.to_string(),
                                    });
                                }
                            });
                            sql_pushes.push(quote! {
                                if let ::core::option::Option::Some(v) = &self.#max {
                                    out.push(::tpt_erp_entity::SqlCondition::DateLe {
                                        key: #key,
                                        value: v.to_string(),
                                    });
                                }
                            });
                        }
                    }
                }
                None => {
                    // Not expressible in SQL: when any of its filters is set, the whole query falls
                    // back to the in-Rust path.
                    let cond = filter_idents
                        .iter()
                        .map(|i| quote! { self.#i.is_some() })
                        .reduce(|a, b| quote! { #a || #b })
                        .unwrap_or_else(|| quote! { false });
                    sql_guards.push(quote! {
                        if #cond {
                            return ::core::option::Option::None;
                        }
                    });
                }
            }
        }
    }

    let (id_ident, id_ty) = id_field.ok_or_else(|| {
        syn::Error::new_spanned(&input, "TptEntity requires exactly one #[id] field")
    })?;

    let filter_name = Ident::new(&format!("{entity}Filter"), entity.span());
    // Pagination is folded into the filter so a single top-level `Query`
    // (axum uses serde_html_form, which mishandles `#[serde(flatten)]`) can
    // carry both paging and filtering without flattening.
    filter_decls.extend(filter_fields.iter().map(|(ident, ty)| {
        quote! { pub #ident: ::core::option::Option<#ty> }
    }));

    let audit_created_at = audit.get("created_at");
    let audit_updated_at = audit.get("updated_at");
    let audit_created_by = audit.get("created_by");
    let audit_updated_by = audit.get("updated_by");

    let auditable_impl = if let (Some(ca), Some(ua), Some(cb), Some(ub)) = (
        audit_created_at,
        audit_updated_at,
        audit_created_by,
        audit_updated_by,
    ) {
        quote! {
            impl ::tpt_erp_entity::Auditable for #entity {
                fn audit_fields(&self) -> ::core::option::Option<::tpt_erp_entity::AuditFields> {
                    ::core::option::Option::Some(::tpt_erp_entity::AuditFields {
                        created_at: self.#ca,
                        updated_at: self.#ua,
                        created_by: self.#cb.clone(),
                        updated_by: self.#ub.clone(),
                    })
                }
            }
        }
    } else {
        quote! {}
    };

    // Override of `EntityTable::stamp_audit`, only when the struct has all four
    // audit columns. On create (`previous` is None) every stamp is set; on replace
    // the stored `created_*` values are kept and only `updated_*` move forward.
    let stamp_audit_fn = if let (Some(ca), Some(ua), Some(cb), Some(ub)) = (
        audit_created_at,
        audit_updated_at,
        audit_created_by,
        audit_updated_by,
    ) {
        quote! {
            fn stamp_audit(
                &mut self,
                now: ::tpt_erp_entity::audit::Timestamp,
                by: ::core::option::Option<&str>,
                previous: ::core::option::Option<&Self>,
            ) {
                let by = by.map(::std::string::String::from);
                match previous {
                    ::core::option::Option::None => {
                        self.#ca = now;
                        self.#cb = by.clone();
                    }
                    ::core::option::Option::Some(prev) => {
                        self.#ca = prev.#ca;
                        self.#cb = prev.#cb.clone();
                    }
                }
                self.#ua = now;
                self.#ub = by;
            }
        }
    } else {
        quote! {}
    };

    let expanded = quote! {
        impl ::tpt_erp_entity::EntityTable for #entity {
            fn table_name() -> &'static str { #table }
            fn id_column() -> &'static str { #id_column }
            type Id = #id_ty;
            type Filter = #filter_name;
            fn id(&self) -> Self::Id { self.#id_ident }
            fn openapi_fields() -> ::std::vec::Vec<::tpt_erp_entity::openapi::OpenApiField> {
                ::std::vec![#(#openapi_entries),*]
            }
            #stamp_audit_fn
        }

        impl ::tpt_erp_entity::Validatable for #entity {
            #[allow(clippy::manual_range_contains)]
            fn validate(&self) -> ::core::result::Result<(), ::tpt_erp_entity::ValidationError> {
                #(#validate_body)*
                ::core::result::Result::Ok(())
            }
        }

        #auditable_impl

        /// Auto-generated all-optional query filter for `#entity`.
        #[derive(Debug, Clone, Default, ::serde::Serialize, ::serde::Deserialize)]
        pub struct #filter_name {
            #(#filter_decls),*
        }

        impl ::tpt_erp_entity::Filter for #filter_name {}

        impl ::tpt_erp_entity::ApplyFilter<#entity> for #filter_name {
            fn matches(&self, entity: &#entity) -> bool {
                #(#apply_body)*
                true
            }

            #[allow(unused_mut)]
            fn sql_conditions(&self) -> ::core::option::Option<::std::vec::Vec<::tpt_erp_entity::SqlCondition>> {
                #(#sql_guards)*
                let mut out: ::std::vec::Vec<::tpt_erp_entity::SqlCondition> = ::std::vec::Vec::new();
                #(#sql_pushes)*
                ::core::option::Option::Some(out)
            }
        }
    };

    Ok(expanded)
}

/// Entry point registered in `lib.rs`.
pub(crate) fn derive_tpt_entity(input: DeriveInput) -> Result<TokenStream> {
    derive(input)
}
