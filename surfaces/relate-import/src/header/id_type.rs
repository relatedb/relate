//! The type of an id column: declared by a header's `{id-type:...}` option or
//! `:T` suffix, set by `--id-type`, or detected from the sample (ADR-1045).

use super::ScalarType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdType {
    Integer,
    Text,
}

impl IdType {
    /// The option key an `:ID` cell's braces carry.
    pub(super) const OPTION: &str = "id-type";

    pub(crate) fn from_scalar(ty: ScalarType) -> Result<Self, ScalarType> {
        match ty {
            ScalarType::Int => Ok(Self::Integer),
            ScalarType::String => Ok(Self::Text),
            other => Err(other),
        }
    }

    pub(crate) fn as_scalar(self) -> ScalarType {
        match self {
            Self::Integer => ScalarType::Int,
            Self::Text => ScalarType::String,
        }
    }

    /// The type an `:ID` cell's `{id-type:T}` option declares, read from the
    /// text between the braces.
    pub(super) fn from_options(options: &str) -> Result<Self, String> {
        const USAGE: &str = "write {id-type:string} or {id-type:int}";
        let (key, value) = options
            .split_once(':')
            .ok_or_else(|| format!("'{options}' is not key:value; {USAGE}"))?;
        if !Self::is_option(key) {
            return Err(format!("unknown id option '{}'; {USAGE}", key.trim()));
        }
        let value = value.trim();
        ScalarType::parse(value)
            .and_then(|ty| Self::from_scalar(ty).ok())
            .ok_or_else(|| format!("'{value}' is not an id type; {USAGE}"))
    }

    /// The type a `:T` suffix on an `:ID` cell names.
    pub(super) fn from_suffix(suffix: &str) -> Result<Self, String> {
        ScalarType::parse(suffix)
            .and_then(|ty| Self::from_scalar(ty).ok())
            .ok_or_else(|| format!("'{suffix}' is not an id type; write :string or :int"))
    }

    /// The type `--id-type` names: `string`, or `int` (`integer`, `long`).
    /// neo4j-admin's `actual` names internal ids, which an import has none of.
    pub fn parse_flag(value: &str) -> Result<Self, String> {
        if value.eq_ignore_ascii_case("actual") {
            return Err(
                "'actual' is not supported: an import has no internal ids; use string or int"
                    .into(),
            );
        }
        Self::from_suffix(value.trim())
            .map_err(|_| format!("'{value}' is not an id type; use string or int"))
    }

    pub(super) fn is_option(key: &str) -> bool {
        key.trim().eq_ignore_ascii_case(Self::OPTION)
    }

    /// The type already settled for an id column, else the inferred one if an
    /// id can have it.
    pub(super) fn settle(
        known: Option<Self>,
        inferred: impl FnOnce() -> ScalarType,
    ) -> Result<Self, ScalarType> {
        known.map_or_else(|| Self::from_scalar(inferred()), Ok)
    }
}
