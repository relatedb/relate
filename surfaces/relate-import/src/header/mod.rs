//! The column vocabulary of an import file: neo4j-admin-style headers
//! (`name:type`, `:ID(group)`, `:START_ID(group)`, `:END_ID(group)`,
//! `:LABEL`, `:TYPE`, `:IGNORE`) and the typed cell coercion behind them.

use std::borrow::Cow;

use relate_core::temporal::Temporal;

mod coerce;
mod id_type;
mod infer;
mod map_literal;
mod point;
mod vector;

pub(crate) use coerce::{coerce_col, coerce_id, col_err, IdKey};
pub use id_type::IdType;
pub(crate) use infer::infer;
use point::is_point_token;
pub use point::point_header_help;
pub(crate) use point::PointSpec;
use vector::is_vector_token;
pub use vector::vector_header_help;
pub(crate) use vector::VectorSpec;

pub(crate) const CELL_SEPARATOR: char = ';';

pub(crate) fn group_labels(tag: &str) -> impl Iterator<Item = &str> {
    tag.split(':').filter(|l| !l.is_empty())
}

pub(crate) fn group_text(g: &Option<String>) -> &str {
    g.as_deref().unwrap_or("")
}

/// The name half of a `name:spec` cell with the whitespace around it removed
/// (`name : string` names the property `name`), or `None` when nothing is
/// left. Interior spaces stay as written.
pub(crate) fn non_empty_name(name: &str) -> Option<&str> {
    let name = name.trim();
    (!name.is_empty()).then_some(name)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cell {
    Null,
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Temporal(Temporal),
    List(Vec<Cell>),
}

impl Cell {
    pub(crate) fn is_missing(&self) -> bool {
        matches!(self, Self::Null) || matches!(self, Self::Str(s) if s.is_empty())
    }

    pub(crate) fn prop_type(&self) -> Option<ScalarType> {
        match self {
            Self::Str(_) => Some(ScalarType::String),
            Self::Int(_) => Some(ScalarType::Int),
            Self::Float(_) => Some(ScalarType::Float),
            Self::Bool(_) => Some(ScalarType::Bool),
            Self::Temporal(t) => ScalarType::of_temporal(t),
            Self::Null | Self::List(_) => None,
        }
    }

    pub(crate) fn text(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Str(s) => Some(Cow::Borrowed(s)),
            Self::Int(i) => Some(Cow::Owned(i.to_string())),
            Self::Float(f) => Some(Cow::Owned(f.to_string())),
            Self::Bool(b) => Some(Cow::Owned(b.to_string())),
            Self::Temporal(t) => Some(Cow::Owned(t.iso_string())),
            Self::Null | Self::List(_) => None,
        }
    }

    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::List(_) => "list",
            Self::Str(_) => "string",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Bool(_) => "boolean",
            Self::Temporal(t) => ScalarType::of_temporal(t).map_or("temporal", ScalarType::name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScalarType {
    String,
    Int,
    Float,
    Bool,
    Date,
    LocalDateTime,
    DateTime,
}

impl ScalarType {
    /// Every scalar type a header can declare, in help order: the one list
    /// the usage text and the unsupported-type error both print.
    const ALL: [Self; 7] = [
        Self::String,
        Self::Int,
        Self::Float,
        Self::Bool,
        Self::Date,
        Self::LocalDateTime,
        Self::DateTime,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "boolean",
            Self::Date => "date",
            Self::LocalDateTime => "localdatetime",
            Self::DateTime => "datetime",
        }
    }

    pub(crate) fn graph_type_name(self) -> &'static str {
        match self {
            Self::String => "STRING",
            Self::Int => "INTEGER",
            Self::Float => "FLOAT",
            Self::Bool => "BOOLEAN",
            Self::Date => "DATE",
            Self::LocalDateTime => "LOCAL DATETIME",
            Self::DateTime => "ZONED DATETIME",
        }
    }

    pub(crate) fn of_temporal(t: &Temporal) -> Option<Self> {
        match t {
            Temporal::Date(_) => Some(Self::Date),
            Temporal::LocalDateTime(_) => Some(Self::LocalDateTime),
            Temporal::DateTime { .. } => Some(Self::DateTime),
            Temporal::CivilDate { .. }
            | Temporal::CivilDateTime { .. }
            | Temporal::CivilZoned(_)
            | Temporal::LocalTime(_)
            | Temporal::Time { .. }
            | Temporal::Duration { .. } => None,
        }
    }

    fn parse(token: &str) -> Option<Self> {
        match token.to_ascii_lowercase().as_str() {
            "string" => Some(Self::String),
            "int" | "long" | "short" | "byte" | "integer" => Some(Self::Int),
            "float" | "double" => Some(Self::Float),
            "boolean" | "bool" => Some(Self::Bool),
            "date" => Some(Self::Date),
            "localdatetime" => Some(Self::LocalDateTime),
            "datetime" => Some(Self::DateTime),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PropSpec {
    Scalar(ScalarType),
    Array(ScalarType),
    Vector(VectorSpec),
    Point(PointSpec),
    PointArray(PointSpec),
}

impl PropSpec {
    pub(crate) fn label(self) -> String {
        match self {
            Self::Scalar(ty) => ty.name().to_string(),
            Self::Array(ty) => format!("{}[]", ty.name()),
            Self::Vector(spec) => spec.label(),
            Self::Point(spec) => spec.label(),
            Self::PointArray(spec) => format!("{}[]", spec.label()),
        }
    }

    pub(crate) fn graph_type_name(self) -> String {
        match self {
            Self::Scalar(ty) => ty.graph_type_name().to_string(),
            Self::Array(ty) => format!("LIST<{} NOT NULL>", ty.graph_type_name()),
            Self::Vector(spec) => format!(
                "VECTOR<{}>({})",
                spec.stored_kind().canonical_name(),
                spec.dimensions
            ),
            Self::Point(_) => "POINT".to_string(),
            Self::PointArray(_) => "LIST<POINT NOT NULL>".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Column {
    Id {
        name: Option<String>,
        group: Option<String>,
        /// The type the header declares; `None` leaves it to the sample.
        ty: Option<IdType>,
    },
    StartId {
        group: Option<String>,
    },
    EndId {
        group: Option<String>,
    },
    Label,
    Type,
    Prop {
        name: String,
        spec: Option<PropSpec>,
    },
    Ignore,
}

fn format_role_name(prefix: &str, tag: &str, group: &Option<String>) -> String {
    format!("{prefix}:{tag}({})", group_text(group))
}

impl Column {
    pub(crate) fn property_name(&self) -> Option<&str> {
        match self {
            Self::Prop { name, .. } => Some(name),
            Self::Id { name, .. } => name.as_deref(),
            Self::StartId { .. } | Self::EndId { .. } | Self::Label | Self::Type | Self::Ignore => {
                None
            }
        }
    }

    /// Settle the column's type. An endpoint takes the type `group_type`
    /// knows for its id group, so it compares equal to the ids it names.
    pub(crate) fn resolve(
        self,
        inferred: impl FnOnce() -> ScalarType,
        group_type: impl FnOnce(&Option<String>) -> Option<IdType>,
        default_id: Option<IdType>,
    ) -> Result<ResolvedColumn, (String, ScalarType)> {
        match self {
            Self::Id { name, group, ty } => {
                let declared = ty.is_some();
                let ty = IdType::settle(ty.or(default_id), inferred).map_err(|bad| {
                    (
                        format_role_name(name.as_deref().unwrap_or(""), "ID", &group),
                        bad,
                    )
                })?;
                Ok(ResolvedColumn::Id {
                    name,
                    group,
                    ty,
                    declared,
                })
            }
            Self::StartId { group } => {
                let ty = IdType::settle(group_type(&group), inferred)
                    .map_err(|bad| (format_role_name("", "START_ID", &group), bad))?;
                Ok(ResolvedColumn::StartId { group, ty })
            }
            Self::EndId { group } => {
                let ty = IdType::settle(group_type(&group), inferred)
                    .map_err(|bad| (format_role_name("", "END_ID", &group), bad))?;
                Ok(ResolvedColumn::EndId { group, ty })
            }
            Self::Label => Ok(ResolvedColumn::Label),
            Self::Type => Ok(ResolvedColumn::Type),
            Self::Ignore => Ok(ResolvedColumn::Ignore),
            Self::Prop { name, spec } => Ok(ResolvedColumn::Prop {
                name,
                spec: spec.unwrap_or_else(|| PropSpec::Scalar(inferred())),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedColumn {
    Id {
        name: Option<String>,
        group: Option<String>,
        ty: IdType,
        /// The header names the type, rather than the sample.
        declared: bool,
    },
    StartId {
        group: Option<String>,
        ty: IdType,
    },
    EndId {
        group: Option<String>,
        ty: IdType,
    },
    Label,
    Type,
    Prop {
        name: String,
        spec: PropSpec,
    },
    Ignore,
}

impl ResolvedColumn {
    pub(crate) fn stored_prop(&self) -> Option<(&str, PropSpec)> {
        match self {
            Self::Prop { name, spec } => Some((name.as_str(), *spec)),
            Self::Id {
                name: Some(name),
                ty,
                ..
            } => Some((name.as_str(), PropSpec::Scalar(ty.as_scalar()))),
            Self::Id { name: None, .. }
            | Self::StartId { .. }
            | Self::EndId { .. }
            | Self::Label
            | Self::Type
            | Self::Ignore => None,
        }
    }

    pub(crate) fn type_label(&self) -> Option<String> {
        match self {
            Self::Prop { spec, .. } => Some(spec.label()),
            Self::Id { ty, .. } | Self::StartId { ty, .. } | Self::EndId { ty, .. } => {
                Some(ty.as_scalar().name().to_string())
            }
            Self::Label | Self::Type | Self::Ignore => None,
        }
    }

    pub(crate) fn schema_column(&self) -> (String, String) {
        (
            self.display_name(),
            self.type_label()
                .unwrap_or_else(|| ScalarType::String.name().to_string()),
        )
    }

    pub(crate) fn display_name(&self) -> String {
        match self {
            Self::Id { name, group, .. } => {
                format_role_name(name.as_deref().unwrap_or(""), "ID", group)
            }
            Self::StartId { group, .. } => format_role_name("", "START_ID", group),
            Self::EndId { group, .. } => format_role_name("", "END_ID", group),
            Self::Label => ":LABEL".into(),
            Self::Type => ":TYPE".into(),
            Self::Ignore => ":IGNORE".into(),
            Self::Prop { name, .. } => name.clone(),
        }
    }
}

#[derive(Clone, Copy)]
enum RoleToken {
    Id,
    StartId,
    EndId,
    Label,
    Type,
    Ignore,
}

impl RoleToken {
    fn parse(token: &str) -> Option<Self> {
        Some(match token.to_ascii_uppercase().as_str() {
            "ID" => Self::Id,
            "START_ID" => Self::StartId,
            "END_ID" => Self::EndId,
            "LABEL" => Self::Label,
            "TYPE" => Self::Type,
            "IGNORE" => Self::Ignore,
            _ => return None,
        })
    }
}

/// A role cell's parts: `ROLE`, the text after `(`, the text between the
/// braces it ends with and the `:T` suffix after them.
struct RoleHead<'a> {
    role: RoleToken,
    tail: Option<&'a str>,
    options: Option<&'a str>,
    suffix: Option<&'a str>,
}

impl RoleHead<'_> {
    /// Whether the cell can only be a header. Data such as `type {name}` also
    /// opens with a role word and ends in braces.
    fn marks_header(&self) -> bool {
        self.tail.is_some()
            || (self.options.is_none_or(|options| {
                options
                    .split_once(':')
                    .is_some_and(|(key, _)| IdType::is_option(key))
            }) && self.suffix.is_none_or(|ty| ScalarType::parse(ty).is_some()))
    }
}

fn split_role_head(spec: &str) -> Option<RoleHead<'_>> {
    // The suffix is the text after the last ':' that follows the group and
    // the braces, which hold colons of their own.
    let after = spec.rfind(['}', ')']).map_or(0, |i| i + 1);
    let (spec, suffix) = match spec[after..].find(':') {
        Some(i) => (
            spec[..after + i].trim_end(),
            Some(spec[after + i + 1..].trim()),
        ),
        None => (spec, None),
    };
    let (spec, options) = match spec.strip_suffix('}').and_then(|s| s.rsplit_once('{')) {
        Some((spec, options)) => (spec.trim_end(), Some(options)),
        None => (spec, None),
    };
    let (head, tail) = match spec.split_once('(') {
        Some((t, rest)) => (t, Some(rest)),
        None => (spec, None),
    };
    Some(RoleHead {
        role: RoleToken::parse(head)?,
        tail,
        options,
        suffix,
    })
}

/// The scalar type names a header accepts, comma-separated: the one spelling
/// of the list in the help page and the unsupported-type error.
pub fn scalar_type_list() -> String {
    let names: Vec<&str> = ScalarType::ALL.iter().map(|t| t.name()).collect();
    names.join(", ")
}

fn unsupported_type(field: &str, token: &str) -> String {
    format!(
        "'{field}': unsupported type '{token}'; use {} (append [] for an array), \
         a point (name:point or name:point{{crs:wgs-84}}, append [] for an array), \
         a vector (name:vector{{dimensions:N}}) or a :ID/:START_ID/:END_ID/:LABEL/:TYPE role",
        scalar_type_list()
    )
}

/// The type families a header's `name:type` tail can name: the one
/// recognizer `parse_column` builds a spec from and `looks_like_header`
/// detects a header with. [`BaseType::classify`] is the single entry: it
/// strips the optional `[]` suffix and names the family together with the
/// base text and the list form, so neither caller can pair them wrongly.
enum BaseType {
    Vector,
    Point,
    Scalar(ScalarType),
}

/// What [`BaseType::classify`] reads off a type spec: the family, the base
/// text the family's own parser takes, and whether the `[]` list form was
/// written.
struct Classified<'a> {
    family: BaseType,
    base: &'a str,
    list: bool,
}

impl BaseType {
    fn classify(spec: &str) -> Option<Classified<'_>> {
        let (base, list) = match spec.strip_suffix("[]") {
            Some(base) => (base, true),
            None => (spec, false),
        };
        let base = base.trim_end();
        let family = if is_vector_token(base) {
            Self::Vector
        } else if is_point_token(base) {
            Self::Point
        } else {
            Self::Scalar(ScalarType::parse(base)?)
        };
        Some(Classified { family, base, list })
    }
}

/// The type an `:ID` cell declares by its `{id-type:T}` option, its `:T`
/// suffix, or both, which must agree.
fn declared_id_type(options: Option<&str>, suffix: Option<&str>) -> Result<Option<IdType>, String> {
    let option = options.map(IdType::from_options).transpose()?;
    let suffix = suffix.map(IdType::from_suffix).transpose()?;
    match (option, suffix) {
        (Some(a), Some(b)) if a != b => Err(format!(
            "the {{id-type:...}} option and the :T suffix name different types ({} and {}); write one",
            a.as_scalar().name(),
            b.as_scalar().name()
        )),
        (option, suffix) => Ok(option.or(suffix)),
    }
}

pub(crate) fn parse_column(field: &str) -> Result<Column, String> {
    let field = field.trim();
    let Some((name, spec)) = field.split_once(':') else {
        if field.is_empty() {
            return Err("empty column name in header; name the property or use :IGNORE".into());
        }
        return Ok(Column::Prop {
            name: field.to_string(),
            spec: None,
        });
    };
    let spec = spec.trim();
    let located = |e: String| format!("'{field}': {e}");
    if let Some(RoleHead {
        role,
        tail,
        options,
        suffix,
    }) = split_role_head(spec)
    {
        let group = tail
            .map(|r| {
                r.strip_suffix(')')
                    .map(str::to_string)
                    .ok_or_else(|| format!("'{field}' is missing a closing ')' after the id group"))
            })
            .transpose()?;
        return match role {
            RoleToken::Id => Ok(Column::Id {
                name: non_empty_name(name).map(str::to_string),
                group,
                ty: declared_id_type(options, suffix).map_err(located)?,
            }),
            _ if suffix.is_some() => Err(located(
                "only ID takes a type suffix; an endpoint has the type of its id group".into(),
            )),
            _ if options.is_some() => Err(located(
                "only ID takes options; an endpoint has the type of its id group".into(),
            )),
            RoleToken::StartId => Ok(Column::StartId { group }),
            RoleToken::EndId => Ok(Column::EndId { group }),
            RoleToken::Label | RoleToken::Type | RoleToken::Ignore if group.is_some() => Err(
                format!("'{field}': only ID, START_ID and END_ID take a group"),
            ),
            RoleToken::Label => Ok(Column::Label),
            RoleToken::Type => Ok(Column::Type),
            RoleToken::Ignore => Ok(Column::Ignore),
        };
    }
    let prop_spec = match BaseType::classify(spec) {
        Some(Classified {
            family: BaseType::Vector,
            base,
            list,
        }) => {
            if list {
                return Err(format!("'{field}': a vector is not an array type"));
            }
            PropSpec::Vector(VectorSpec::parse(base).map_err(located)?)
        }
        Some(Classified {
            family: BaseType::Point,
            base,
            list,
        }) => {
            let point = PointSpec::parse(base).map_err(located)?;
            if list {
                PropSpec::PointArray(point)
            } else {
                PropSpec::Point(point)
            }
        }
        Some(Classified {
            family: BaseType::Scalar(ty),
            list,
            ..
        }) => {
            if list {
                PropSpec::Array(ty)
            } else {
                PropSpec::Scalar(ty)
            }
        }
        None => return Err(unsupported_type(field, spec)),
    };
    let Some(name) = non_empty_name(name) else {
        return Err(format!(
            "'{field}': a typed property needs a name before ':'"
        ));
    };
    Ok(Column::Prop {
        name: name.to_string(),
        spec: Some(prop_spec),
    })
}

pub(crate) fn looks_like_header(fields: &[String]) -> bool {
    fields.iter().any(|f| {
        f.split_once(':').is_some_and(|(_, spec)| {
            let spec = spec.trim();
            split_role_head(spec).is_some_and(|head| head.marks_header())
                || BaseType::classify(spec).is_some()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_around_the_colon_is_not_part_of_the_name() {
        let prop = |name: &str, spec| Column::Prop {
            name: name.into(),
            spec: Some(spec),
        };
        assert_eq!(
            parse_column("name : string"),
            Ok(prop("name", PropSpec::Scalar(ScalarType::String)))
        );
        assert_eq!(
            parse_column("tags : string[]"),
            Ok(prop("tags", PropSpec::Array(ScalarType::String)))
        );
        assert_eq!(
            parse_column("tags:string []"),
            Ok(prop("tags", PropSpec::Array(ScalarType::String)))
        );
        assert_eq!(
            parse_column("name : string"),
            parse_column("name:string"),
            "a spaced colon reads like the unspaced header"
        );
        assert_eq!(
            parse_column(" name :ID"),
            Ok(Column::Id {
                name: Some("name".into()),
                group: None,
                ty: None,
            })
        );
        match parse_column("x : point").unwrap() {
            Column::Prop { name, spec } => {
                assert_eq!(name, "x");
                assert!(matches!(spec, Some(PropSpec::Point(_))));
            }
            other => panic!("expected a point property, got {other:?}"),
        }
        assert!(looks_like_header(&["tags:string []".to_string()]));
    }

    #[test]
    fn an_interior_space_in_a_name_stays_as_written() {
        assert_eq!(
            parse_column("first name : string"),
            Ok(Column::Prop {
                name: "first name".into(),
                spec: Some(PropSpec::Scalar(ScalarType::String)),
            })
        );
    }

    #[test]
    fn a_blank_name_before_the_colon_is_refused() {
        assert!(parse_column("  : string")
            .unwrap_err()
            .contains("needs a name"));
    }

    #[test]
    fn the_unsupported_type_error_lists_every_scalar_type_the_help_does() {
        for ty in ScalarType::ALL {
            assert_eq!(ScalarType::parse(ty.name()), Some(ty));
        }
        let err = parse_column("span:duration").unwrap_err();
        assert!(
            err.contains(&scalar_type_list()) && err.contains("vector") && err.contains("point"),
            "{err}"
        );
        assert_eq!(
            scalar_type_list(),
            "string, int, float, boolean, date, localdatetime, datetime"
        );
    }

    #[test]
    fn parses_roles_groups_types_and_arrays() {
        assert_eq!(
            parse_column("id:ID(City)").unwrap(),
            Column::Id {
                name: Some("id".into()),
                group: Some("City".into()),
                ty: None,
            }
        );
        assert_eq!(
            parse_column(":ID(City)").unwrap(),
            Column::Id {
                name: None,
                group: Some("City".into()),
                ty: None,
            }
        );
        assert_eq!(
            parse_column(":START_ID(Person)").unwrap(),
            Column::StartId {
                group: Some("Person".into()),
            }
        );
        assert_eq!(
            parse_column(":END_ID").unwrap(),
            Column::EndId { group: None }
        );
        assert_eq!(parse_column(":LABEL").unwrap(), Column::Label);
        assert_eq!(parse_column(":TYPE").unwrap(), Column::Type);
        assert_eq!(parse_column(":IGNORE").unwrap(), Column::Ignore);
        assert_eq!(
            parse_column("tags:string[]").unwrap(),
            Column::Prop {
                name: "tags".into(),
                spec: Some(PropSpec::Array(ScalarType::String)),
            }
        );
        assert_eq!(
            parse_column("age:long").unwrap(),
            Column::Prop {
                name: "age".into(),
                spec: Some(PropSpec::Scalar(ScalarType::Int)),
            }
        );
        assert_eq!(
            parse_column("plain").unwrap(),
            Column::Prop {
                name: "plain".into(),
                spec: None,
            }
        );
        assert!(parse_column("when:duration")
            .unwrap_err()
            .contains("unsupported type"));
        assert!(parse_column("tags:string(city)")
            .unwrap_err()
            .contains("unsupported type"));
        assert!(parse_column("").unwrap_err().contains("empty column name"));
        for grouped in [":LABEL(G)", ":TYPE(G)", ":IGNORE(G)"] {
            assert!(
                parse_column(grouped)
                    .unwrap_err()
                    .contains("only ID, START_ID and END_ID take a group"),
                "{grouped}"
            );
        }
        assert!(parse_column(":int").unwrap_err().contains("needs a name"));
        assert!(parse_column("id:ID(unclosed")
            .unwrap_err()
            .contains("closing ')'"));
    }

    #[test]
    fn an_id_cell_declares_its_type_in_braces() {
        for (field, name, group, ty) in [
            (
                "c:ID(P){id-type:string}",
                Some("c"),
                Some("P"),
                IdType::Text,
            ),
            (":ID{id-type:long}", None, None, IdType::Integer),
            (
                "c:id(P) { ID-Type : int }",
                Some("c"),
                Some("P"),
                IdType::Integer,
            ),
            (
                "c:ID(a{b){id-type:string}",
                Some("c"),
                Some("a{b"),
                IdType::Text,
            ),
        ] {
            assert_eq!(
                parse_column(field),
                Ok(Column::Id {
                    name: name.map(str::to_string),
                    group: group.map(str::to_string),
                    ty: Some(ty),
                }),
                "{field}"
            );
            assert!(looks_like_header(&[field.to_string()]), "{field}");
        }
        for (field, needle) in [
            ("c:ID(P){id-type:float}", "'float' is not an id type"),
            ("c:ID(P){label:Q}", "unknown id option 'label'"),
            ("c:ID(P){}", "not key:value"),
            ("c:ID(P{id-type:string}", "closing ')'"),
            (":START_ID(P){id-type:string}", "only ID takes options"),
            (":LABEL{id-type:string}", "only ID takes options"),
        ] {
            let err = parse_column(field).unwrap_err();
            assert!(
                err.contains(needle) && err.contains(&format!("'{field}'")),
                "{field}: {err}"
            );
        }
    }

    #[test]
    fn an_id_cell_declares_its_type_with_a_suffix() {
        for (field, group, ty) in [
            ("c:ID(P):string", Some("P"), IdType::Text),
            ("c:ID:int", None, IdType::Integer),
            ("c:ID(a:b) : long", Some("a:b"), IdType::Integer),
            ("c:ID(P){id-type:string}:string", Some("P"), IdType::Text),
        ] {
            assert_eq!(
                parse_column(field),
                Ok(Column::Id {
                    name: Some("c".into()),
                    group: group.map(str::to_string),
                    ty: Some(ty),
                }),
                "{field}"
            );
            assert!(looks_like_header(&[field.to_string()]), "{field}");
        }
        for (field, needle) in [
            ("c:ID(P):float", "'float' is not an id type"),
            ("c:ID(P){id-type:int}:string", "different types"),
            (":START_ID(P):string", "only ID takes a type suffix"),
            (":END_ID:int", "only ID takes a type suffix"),
        ] {
            let err = parse_column(field).unwrap_err();
            assert!(err.contains(needle), "{field}: {err}");
        }
        assert!(!looks_like_header(&["a:type:foo".to_string()]));
    }

    #[test]
    fn a_data_cell_ending_in_braces_is_not_a_header() {
        // `type {name}` opens with a role word and ends in braces.
        assert!(!looks_like_header(&["a:type {name}".to_string()]));
        assert!(!looks_like_header(&["a:ID{label:Q}".to_string()]));
        assert!(looks_like_header(&["a:ID(P){label:Q}".to_string()]));
        assert!(looks_like_header(&["a:ID{id-type:string}".to_string()]));
    }

    #[test]
    fn a_declared_or_known_group_type_wins_over_the_sample() {
        let declared = parse_column("c:ID(P){id-type:string}")
            .unwrap()
            .resolve(|| ScalarType::Int, |_| None, None)
            .unwrap();
        assert!(matches!(
            declared,
            ResolvedColumn::Id {
                ty: IdType::Text,
                declared: true,
                ..
            }
        ));
        let endpoint = parse_column(":END_ID(P)")
            .unwrap()
            .resolve(|| ScalarType::Float, |_| Some(IdType::Text), None)
            .unwrap();
        assert!(matches!(
            endpoint,
            ResolvedColumn::EndId {
                ty: IdType::Text,
                ..
            }
        ));
    }

    #[test]
    fn resolved_column_labels_and_id_type_validation() {
        let label = parse_column(":LABEL")
            .unwrap()
            .resolve(|| ScalarType::Int, |_| None, None)
            .unwrap();
        assert_eq!(label.type_label(), None);
        assert_eq!(label.stored_prop(), None);

        let tags = parse_column("tags:string[]")
            .unwrap()
            .resolve(|| ScalarType::String, |_| None, None)
            .unwrap();
        assert_eq!(tags.type_label().as_deref(), Some("string[]"));

        let id = parse_column("id:ID(P)")
            .unwrap()
            .resolve(|| ScalarType::Int, |_| None, None)
            .unwrap();
        assert_eq!(id.type_label().as_deref(), Some("int"));
        assert_eq!(
            id.stored_prop(),
            Some(("id", PropSpec::Scalar(ScalarType::Int)))
        );

        let bad_id =
            parse_column("id:ID(P)")
                .unwrap()
                .resolve(|| ScalarType::Float, |_| None, None);
        assert_eq!(bad_id, Err(("id:ID(P)".into(), ScalarType::Float)));
    }

    #[test]
    fn vector_headers_parse_in_either_key_order_and_refuse_the_rest() {
        let c = parse_column("emb:vector{dimensions: 3, coordinateType: Double}").unwrap();
        let Column::Prop {
            name,
            spec: Some(PropSpec::Vector(spec)),
        } = c
        else {
            panic!("not a vector")
        };
        assert_eq!((name.as_str(), spec.dimensions), ("emb", 3));
        assert_eq!(spec.label(), "vector{coordinateType:double,dimensions:3}");
        let bare = parse_column("emb:vector{dimensions: 3}").unwrap();
        let Column::Prop {
            name,
            spec: Some(PropSpec::Vector(spec)),
        } = bare
        else {
            panic!("not a vector")
        };
        assert!(spec.coord.is_none());
        assert_eq!(spec.stored_kind(), relate_model::DEFAULT_STORED_VECTOR_KIND);
        assert_eq!(spec.label(), "vector{dimensions:3}");
        assert_eq!((name.as_str(), spec.dimensions), ("emb", 3));
        for bad in [
            "emb:vector",
            "emb:vector{}",
            "emb:vector{dimensions:0,coordinateType:int}",
            "emb:vector{coordinateType:int}",
            "emb:vector{coordinateType:float16,dimensions:4}",
            "emb:vector{coordinateType:int,coordinateType:long,dimensions:4}",
            "emb:vector{coordinateType:int,dimensions:4,dimensions:5}",
            "emb:vector{coordinateType:int,dimensions:4}[]",
            ":vector{coordinateType:int,dimensions:4}",
        ] {
            assert!(parse_column(bad).is_err(), "{bad}");
        }
        assert!(looks_like_header(&[
            "x:vector{coordinateType:int,dimensions:2}".to_string()
        ]));
        assert!(parse_column("e:Vector{coordinateType:int,dimensions:2}").is_ok());
        assert!(!looks_like_header(&["a:日本語日本語".to_string()]));
    }

    #[test]
    fn header_detection_needs_a_role_or_type() {
        let row = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(looks_like_header(&row(&[":START_ID(A)", ":END_ID(B)"])));
        assert!(looks_like_header(&row(&["name:string"])));
        assert!(!looks_like_header(&row(&["0", "1"])));
    }
}
