//! Database table mapping and the per-entity query `Filter`.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// The set of bounds an entity's primary-key type must satisfy so the generated
/// Axum router can extract it from a path / serialise it in JSON.
pub trait EntityId:
    Clone
    + Send
    + Sync
    + std::fmt::Debug
    + Ord
    + Eq
    + std::hash::Hash
    + Serialize
    + DeserializeOwned
    + std::str::FromStr
    + std::fmt::Display
{
}

impl<T> EntityId for T where
    T: Clone
        + Send
        + Sync
        + std::fmt::Debug
        + Ord
        + Eq
        + std::hash::Hash
        + Serialize
        + DeserializeOwned
        + std::str::FromStr
        + std::fmt::Display
{
}

/// A queryable entity. The derive implements this for every `#[derive(TptEntity)]`
/// struct, recording the SQL table name and the generated [`Filter`] type.
pub trait EntityTable: Sized {
    /// The SQL table (or view) this entity is persisted in.
    fn table_name() -> &'static str;

    /// The primary-key column name. Defaults to `"id"` when not overridden.
    fn id_column() -> &'static str {
        "id"
    }

    /// The strongly-typed primary key.
    type Id: EntityId;

    /// The all-optional filter produced by the derive for list/search endpoints.
    type Filter: Filter;

    /// Extract the primary key from an instance.
    fn id(&self) -> Self::Id;

    /// The fields OpenAPI describes for this entity. The derive fills this in from the struct;
    /// a hand-written impl that leaves it empty gets an unconstrained schema.
    fn openapi_fields() -> Vec<crate::openapi::OpenApiField> {
        Vec::new()
    }

    /// Server-side audit stamping, run by the generated API handlers before a
    /// write. `previous` is `None` on create and the stored row on replace, so an
    /// implementation can keep the original `created_*` values. The derive overrides
    /// this when the struct carries audit columns; the default does nothing.
    fn stamp_audit(
        &mut self,
        _now: crate::audit::Timestamp,
        _by: Option<&str>,
        _previous: Option<&Self>,
    ) {
    }
}

/// Marker bound for the generated per-entity filter struct.
///
/// Filters are all-`Option` field bags the list endpoint deserialises from the
/// query string. They also implement [`ApplyFilter`] so the in-memory repository
/// (and any backend that wants to) can match entities without hand-written code.
pub trait Filter: Default + DeserializeOwned + Send + Sync + std::fmt::Debug + Clone {}

/// Implemented by the generated filter so a backend can test membership.
///
/// Equality semantics only (each `Some(field)` must equal the entity's field);
/// more expressive predicates are the backend's responsibility.
pub trait ApplyFilter<E>: Send + Sync {
    /// Whether `entity` satisfies this filter.
    fn matches(&self, entity: &E) -> bool;

    /// The same filter as SQL conditions over a JSON `data` column, or `None` when some active
    /// predicate cannot be expressed that way.
    ///
    /// `None` means the caller must fetch the rows and call [`ApplyFilter::matches`]. Returning
    /// `Some` must agree exactly with `matches`. The derive only offers conditions for field
    /// types whose JSON form compares the same way as the Rust value (strings, integers, booleans,
    /// dates), and never for fields renamed with serde.
    fn sql_conditions(&self) -> Option<Vec<SqlCondition>> {
        None
    }
}

/// One predicate over a stored entity's JSON, as produced by [`ApplyFilter::sql_conditions`].
///
/// `key` is the JSON field name, which is the struct field's identifier.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlCondition {
    /// The field equals `value`, compared as JSON.
    JsonEq {
        key: &'static str,
        value: serde_json::Value,
    },
    /// The field is at least `value`. Numbers compare numerically.
    JsonGe {
        key: &'static str,
        value: serde_json::Value,
    },
    /// The field is at most `value`. Numbers compare numerically.
    JsonLe {
        key: &'static str,
        value: serde_json::Value,
    },
    /// The text field contains `needle`, case-sensitively, like `str::contains`.
    TextContains { key: &'static str, needle: String },
    /// The text field starts with `prefix`, like `str::starts_with`.
    TextPrefix { key: &'static str, prefix: String },
    /// The date field (ISO `YYYY-MM-DD`) is on or after `value`.
    DateGe { key: &'static str, value: String },
    /// The date field (ISO `YYYY-MM-DD`) is on or before `value`.
    DateLe { key: &'static str, value: String },
}
