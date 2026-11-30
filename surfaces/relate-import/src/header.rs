//! The column vocabulary of an import file: neo4j-admin-style headers
//! (`name:type`, `:ID(group)`, `:START_ID(group)`, `:END_ID(group)`,
//! `:LABEL`, `:TYPE`, `:IGNORE`) and the typed cell coercion behind them.

use std::sync::Arc;

use relate_core::temporal::{parse_iso, Temporal};
use relate_core::{Value, VectorCoordKind};
use relate_model::{dimension_range_text, Coord, CoordError, VectorCoords, VECTOR_DIMENSION_RANGE};

/// The separator inside an array cell (`tags:string[]`): fixed, so no flag.
pub const ARRAY_DELIMITER: char = ';';

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    /// A Parquet timestamp or date, already a typed temporal value.
    Temporal(Temporal),
    /// A Parquet list or fixed-size list of numbers (an embedding).
    List(Vec<Cell>),
}

impl Cell {
    /// The value's kind, for messages.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Str(_) => "string",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Bool(_) => "boolean",
            Self::Temporal(t) => PropType::of_temporal(t).name(),
            Self::List(_) => "list",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropType {
    String,
    Int,
    Float,
    Bool,
    Date,
    LocalDateTime,
    DateTime,
    /// A fixed-size numeric vector (`name:vector{coordinateType:T,dimensions:N}`).
    Vector(VectorSpec),
}

/// A declared vector type: the coordinate kind and the dimension every
/// value must have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorSpec {
    pub coord: VectorCoordKind,
    pub dimensions: u16,
}

impl VectorSpec {
    /// Neo4j's coordinate-type names (`float` is 32-bit); the reduced-float
    /// kinds are not admitted. The one table both directions read.
    const KINDS: [(&'static str, VectorCoordKind); 6] = [
        ("byte", VectorCoordKind::Int8),
        ("short", VectorCoordKind::Int16),
        ("int", VectorCoordKind::Int32),
        ("long", VectorCoordKind::Int64),
        ("float", VectorCoordKind::Float32),
        ("double", VectorCoordKind::Float64),
    ];

    /// The header grammar, as every message spells it.
    const SYNTAX: &'static str = "vector{coordinateType:TYPE,dimensions:N}";

    fn kind(token: &str) -> Option<VectorCoordKind> {
        Self::KINDS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(token))
            .map(|(_, kind)| *kind)
    }

    fn kind_name(coord: VectorCoordKind) -> &'static str {
        Self::KINDS
            .iter()
            .find(|(_, kind)| *kind == coord)
            .map_or_else(|| coord.canonical_name(), |(name, _)| name)
    }

    /// Parse `vector{coordinateType:float,dimensions:3}` (keys in either
    /// order, spaces allowed). Both keys are required.
    fn parse(token: &str) -> Result<Self, String> {
        let names: Vec<&str> = Self::KINDS.iter().map(|(name, _)| *name).collect();
        let usage = &format!(
            "write {} with TYPE one of {}",
            Self::SYNTAX,
            names.join(", ")
        );
        let body = vector_body(token)
            .and_then(|r| r.strip_suffix('}'))
            .ok_or_else(|| format!("a vector type needs its braces: {usage}"))?;
        let (mut coord, mut dimensions) = (None, None);
        for entry in body.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (key, value) = entry
                .split_once(':')
                .ok_or_else(|| format!("'{entry}' is not key:value; {usage}"))?;
            match key.trim().to_ascii_lowercase().as_str() {
                "coordinatetype" => {
                    if coord.is_some() {
                        return Err("coordinateType is given twice".to_string());
                    }
                    coord = Some(Self::kind(value.trim()).ok_or_else(|| {
                        format!(
                            "'{}' is not a vector coordinate type; {usage}",
                            value.trim()
                        )
                    })?);
                }
                "dimensions" => {
                    if dimensions.is_some() {
                        return Err("dimensions is given twice".to_string());
                    }
                    let n: i64 = value
                        .trim()
                        .parse()
                        .map_err(|_| format!("'{}' is not a dimension count", value.trim()))?;
                    if !VECTOR_DIMENSION_RANGE.contains(&n) {
                        return Err(format!(
                            "dimensions must be {}, not {n}",
                            dimension_range_text()
                        ));
                    }
                    dimensions = Some(u16::try_from(n).map_err(|_| {
                        format!("dimensions must be {}, not {n}", dimension_range_text())
                    })?);
                }
                other => return Err(format!("unknown vector key '{other}'; {usage}")),
            }
        }
        match (coord, dimensions) {
            (Some(coord), Some(dimensions)) => Ok(Self { coord, dimensions }),
            _ => Err(format!("a vector type needs both keys; {usage}")),
        }
    }

    /// The header spelling, for reports and messages.
    pub fn label(self) -> String {
        format!(
            "vector{{coordinateType:{},dimensions:{}}}",
            Self::kind_name(self.coord),
            self.dimensions
        )
    }
}

impl PropType {
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "boolean",
            Self::Date => "date",
            Self::LocalDateTime => "localdatetime",
            Self::DateTime => "datetime",
            Self::Vector(_) => "vector",
        }
    }

    /// The type's full spelling: [`Self::name`], and for a vector its
    /// declared coordinate type and dimensions.
    pub fn label(self) -> String {
        match self {
            Self::Vector(spec) => spec.label(),
            other => other.name().to_string(),
        }
    }

    /// The type a temporal value is stored as.
    pub fn of_temporal(t: &Temporal) -> Self {
        match t {
            Temporal::Date(_) | Temporal::CivilDate { .. } => Self::Date,
            Temporal::LocalDateTime(_) | Temporal::CivilDateTime { .. } => Self::LocalDateTime,
            _ => Self::DateTime,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    Id(Option<String>),
    StartId(Option<String>),
    EndId(Option<String>),
    Label,
    Type,
    Prop,
    Ignore,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub role: Role,
    /// The property name (empty for a role column with no property).
    pub name: String,
    /// `None` = infer from the sampled values.
    pub ty: Option<PropType>,
    pub array: bool,
}

/// Parse one header field. The error names the fix.
pub fn parse_column(field: &str) -> Result<Column, String> {
    let field = field.trim();
    let Some((name, spec)) = field.split_once(':') else {
        return Ok(Column {
            role: Role::Prop,
            name: field.to_string(),
            ty: None,
            array: false,
        });
    };
    let (token, group) = match spec.split_once('(') {
        Some((t, rest)) => (
            t,
            Some(
                rest.strip_suffix(')')
                    .ok_or_else(|| {
                        format!("'{field}' is missing a closing ')' after the id group")
                    })?
                    .to_string(),
            ),
        ),
        None => (spec, None),
    };
    let role = match token.to_ascii_uppercase().as_str() {
        "ID" => Some(Role::Id(group.clone())),
        "START_ID" => Some(Role::StartId(group.clone())),
        "END_ID" => Some(Role::EndId(group.clone())),
        "LABEL" => Some(Role::Label),
        "TYPE" => Some(Role::Type),
        "IGNORE" => Some(Role::Ignore),
        _ => None,
    };
    if let Some(role) = role {
        let is_id = matches!(role, Role::Id(_) | Role::StartId(_) | Role::EndId(_));
        if group.is_some() && !is_id {
            return Err(format!(
                "'{field}': only ID, START_ID and END_ID take a group"
            ));
        }
        return Ok(Column {
            role,
            name: name.to_string(),
            ty: None,
            array: false,
        });
    }
    let (base, array) = match token.strip_suffix("[]") {
        Some(base) => (base, true),
        None => (token, false),
    };
    if is_vector_token(base) {
        if array {
            return Err(format!("'{field}': a vector is not an array type"));
        }
        if name.is_empty() {
            return Err(format!(
                "'{field}': a typed property needs a name before ':'"
            ));
        }
        let spec = VectorSpec::parse(base).map_err(|e| format!("'{field}': {e}"))?;
        return Ok(Column {
            role: Role::Prop,
            name: name.to_string(),
            ty: Some(PropType::Vector(spec)),
            array: false,
        });
    }
    let ty = PropType::parse(base).ok_or_else(|| {
        format!(
            "'{field}': unsupported type '{token}'; use string, int, float, boolean \
             (append [] for an array) or a :ID/:START_ID/:END_ID/:LABEL/:TYPE role"
        )
    })?;
    if name.is_empty() {
        return Err(format!(
            "'{field}': a typed property needs a name before ':'"
        ));
    }
    Ok(Column {
        role: Role::Prop,
        name: name.to_string(),
        ty: Some(ty),
        array,
    })
}

/// What follows the `vector{` head of a type token (the rest of the braces),
/// or `None` when the token is not a vector spelling. The one recognizer:
/// the case-insensitive head is matched on a char boundary, so any cell text
/// is safe to ask.
fn vector_body(token: &str) -> Option<&str> {
    let t = token.trim();
    t.get(..6)?.eq_ignore_ascii_case("vector").then_some(())?;
    t[6..].trim_start().strip_prefix('{')
}

/// Whether a type token spells a vector.
fn is_vector_token(token: &str) -> bool {
    vector_body(token).is_some()
}

/// A first row is a header iff some field carries a role or a known type.
pub fn looks_like_header(fields: &[String]) -> bool {
    fields.iter().any(|f| {
        f.split_once(':').is_some_and(|(_, spec)| {
            let token = spec.split('(').next().unwrap_or("");
            let token = token.strip_suffix("[]").unwrap_or(token);
            is_vector_token(token)
                || matches!(
                    token.to_ascii_uppercase().as_str(),
                    "ID" | "START_ID" | "END_ID" | "LABEL" | "TYPE" | "IGNORE"
                )
                || PropType::parse(token).is_some()
        })
    })
}

/// The type the sampled non-empty values agree on; strings otherwise.
pub fn infer<'a>(samples: impl Iterator<Item = &'a str>) -> PropType {
    let (mut int, mut float, mut boolean, mut any) = (true, true, true, false);
    for s in samples.filter(|s| !s.is_empty()) {
        any = true;
        int &= s.trim().parse::<i64>().is_ok();
        float &= s.trim().parse::<f64>().is_ok();
        boolean &= parse_bool(s).is_some();
    }
    match (any, int, float, boolean) {
        (true, true, _, _) => PropType::Int,
        (true, _, true, _) => PropType::Float,
        (true, _, _, true) => PropType::Bool,
        _ => PropType::String,
    }
}

/// Coerce one cell to a property value. `Ok(None)` = absent (empty cell).
pub fn coerce(cell: &Cell, ty: PropType, array: bool) -> Result<Option<Value>, String> {
    match cell {
        Cell::Null => Ok(None),
        Cell::Str(s) if s.is_empty() => Ok(None),
        Cell::Str(s) if array => {
            let items = s
                .split(ARRAY_DELIMITER)
                .map(|part| scalar(&Cell::Str(part.to_string()), ty))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(Value::List(Arc::new(items))))
        }
        other => scalar(other, ty).map(Some),
    }
}

/// The one boolean vocabulary, shared by inference and coercion.
fn parse_bool(s: &str) -> Option<bool> {
    match s.trim() {
        "true" | "TRUE" | "True" => Some(true),
        "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// One parsed coordinate, before it meets its kind's rules.
#[derive(Clone, Copy)]
enum Num {
    I(i64),
    F(f64),
}

/// Build a `VECTOR` value: the length must be the declared dimension, and
/// every coordinate follows the kind's rules (`VectorCoordKind::coerce`:
/// integers within the width, floats rounded to the kind's precision, a
/// non-finite or overflowing value refused).
fn vector_value(spec: VectorSpec, nums: &[Num]) -> Result<Value, String> {
    if nums.len() != usize::from(spec.dimensions) {
        return Err(format!(
            "has {} coordinates, the column declares {}",
            nums.len(),
            spec.dimensions
        ));
    }
    let kind = spec.coord;
    let mut coords: Vec<Coord> = Vec::with_capacity(nums.len());
    for (at, num) in nums.iter().enumerate() {
        let coord = match (*num, kind.is_integer()) {
            (Num::I(i), true) if kind.holds_int(i) => Coord::I(i),
            (Num::I(_), true) => {
                return Err(format!("coordinate {at} is outside {}", spec.label()))
            }
            (Num::I(i), false) => kind.coerce(i as f64).map_err(|e| coord_error(at, e))?,
            (Num::F(f), _) => kind.coerce(f).map_err(|e| coord_error(at, e))?,
        };
        coords.push(coord);
    }
    let packed = VectorCoords::from_coords(kind, coords.into_iter())
        .ok_or_else(|| format!("the coordinates do not fit {}", spec.label()))?;
    Ok(Value::vector(kind, packed))
}

fn coord_error(at: usize, e: CoordError) -> String {
    match e {
        CoordError::NonFinite => format!("coordinate {at} is not finite"),
        CoordError::Overflow => format!("coordinate {at} is outside the coordinate type's range"),
        CoordError::Inexact => format!("coordinate {at} overflows the coordinate type"),
    }
}

/// The temporal forms an import stores: a calendar date, a local datetime,
/// or an instant with a fixed offset (a `Z` zone is the zero offset). A
/// far-year form or a named time zone is refused rather than narrowed.
fn storable(t: Temporal) -> Result<Temporal, String> {
    match t {
        Temporal::Date(_) | Temporal::LocalDateTime(_) => Ok(t),
        Temporal::DateTime {
            utc,
            offset,
            zone: None,
        } => Ok(Temporal::DateTime {
            utc,
            offset,
            zone: None,
        }),
        Temporal::DateTime {
            utc,
            offset: 0,
            zone: Some(z),
        } if z == "Z" => Ok(Temporal::DateTime {
            utc,
            offset: 0,
            zone: None,
        }),
        other => Err(format!(
            "{} is not importable: use a date, a local datetime or a datetime with a fixed offset (no named zone, years within ±262142)",
            other.iso_string()
        )),
    }
}

fn scalar(cell: &Cell, ty: PropType) -> Result<Value, String> {
    let bad = |what: &str, s: &str| format!("'{s}' is not a valid {what}");
    match (cell, ty) {
        (Cell::Str(s), PropType::String) => Ok(Value::String(Arc::from(s.as_str()))),
        (Cell::Str(s), PropType::Int) => {
            s.trim().parse().map(Value::Int).map_err(|_| bad("int", s))
        }
        (Cell::Str(s), PropType::Float) => s
            .trim()
            .parse()
            .map(Value::Float)
            .map_err(|_| bad("float", s)),
        (Cell::Str(s), PropType::Bool) => parse_bool(s)
            .map(Value::Bool)
            .ok_or_else(|| bad("boolean", s)),
        (Cell::Int(i), PropType::Int) => Ok(Value::Int(*i)),
        (Cell::Int(i), PropType::Float) => {
            let f = *i as f64;
            // exact when the float converts back to the same integer (i128:
            // `f as i64` saturates at the top of the range)
            if f as i128 == i128::from(*i) {
                Ok(Value::Float(f))
            } else {
                Err(format!("{i} is not exactly representable as a float"))
            }
        }
        (Cell::Int(i), PropType::String) => Ok(Value::String(Arc::from(i.to_string().as_str()))),
        (Cell::Float(f), PropType::String) => Ok(Value::String(Arc::from(f.to_string().as_str()))),
        (Cell::Bool(b), PropType::String) => Ok(Value::String(Arc::from(b.to_string().as_str()))),
        (Cell::Float(f), PropType::Float) => Ok(Value::Float(*f)),
        (Cell::Bool(b), PropType::Bool) => Ok(Value::Bool(*b)),
        (Cell::Str(s), PropType::Date | PropType::LocalDateTime | PropType::DateTime) => {
            let parsed = parse_iso(ty.name(), s)
                .map_err(|e| format!("'{s}' is not a valid {}: {e}", ty.name()))?;
            storable(parsed).map(Value::Temporal)
        }
        (Cell::Str(s), PropType::Vector(spec)) => {
            let nums = s
                .split(ARRAY_DELIMITER)
                .map(|part| {
                    let part = part.trim();
                    part.parse::<i64>()
                        .map(Num::I)
                        .or_else(|_| part.parse::<f64>().map(Num::F))
                        .map_err(|_| format!("'{part}' is not a number"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            vector_value(spec, &nums)
        }
        (Cell::List(items), PropType::Vector(spec)) => {
            let nums = items
                .iter()
                .map(|c| match c {
                    Cell::Int(i) => Ok(Num::I(*i)),
                    Cell::Float(f) => Ok(Num::F(*f)),
                    other => Err(format!(
                        "a {} element cannot be a vector coordinate",
                        other.kind()
                    )),
                })
                .collect::<Result<Vec<_>, _>>()?;
            vector_value(spec, &nums)
        }
        (Cell::List(_), _) => Err(format!(
            "a list column must be declared as {}, not {}",
            VectorSpec::SYNTAX,
            ty.name()
        )),
        (Cell::Temporal(t), PropType::String) => {
            Ok(Value::String(Arc::from(t.iso_string().as_str())))
        }
        (Cell::Temporal(t), want) if PropType::of_temporal(t) == want => {
            Ok(Value::Temporal(t.clone()))
        }
        (cell, ty) => Err(format!(
            "a {} value cannot be read as {}",
            cell.kind(),
            ty.name()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_roles_groups_types_and_arrays() {
        let c = parse_column("id:ID(City)").unwrap();
        assert_eq!(
            (c.role, c.name.as_str()),
            (Role::Id(Some("City".into())), "id")
        );
        assert_eq!(
            parse_column(":START_ID(Person)").unwrap().role,
            Role::StartId(Some("Person".into()))
        );
        let tags = parse_column("tags:string[]").unwrap();
        assert!(tags.array && tags.ty == Some(PropType::String));
        assert_eq!(parse_column("age:long").unwrap().ty, Some(PropType::Int));
        assert!(parse_column("when:duration")
            .unwrap_err()
            .contains("unsupported type"));
    }

    #[test]
    fn vector_headers_parse_in_either_key_order_and_refuse_the_rest() {
        let c = parse_column("emb:vector{dimensions: 3, coordinateType: Double}").unwrap();
        let PropType::Vector(spec) = c.ty.unwrap() else {
            panic!("not a vector")
        };
        assert_eq!((c.name.as_str(), spec.dimensions), ("emb", 3));
        assert_eq!(spec.label(), "vector{coordinateType:double,dimensions:3}");
        for bad in [
            "emb:vector",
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
        // case-insensitive head, parsed the same way it is recognized
        assert!(parse_column("e:Vector{coordinateType:int,dimensions:2}").is_ok());
        // any cell text is safe to ask: a multi-byte char straddling the head
        assert!(!looks_like_header(&["a:日本語日本語".to_string()]));
    }

    #[test]
    fn header_detection_needs_a_role_or_type() {
        let row = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(looks_like_header(&row(&[":START_ID(A)", ":END_ID(B)"])));
        assert!(looks_like_header(&row(&["name:string"])));
        assert!(!looks_like_header(&row(&["0", "1"])));
    }

    #[test]
    fn inference_and_coercion() {
        assert_eq!(infer(["1", "2", ""].into_iter()), PropType::Int);
        assert_eq!(infer(["1", "2.5"].into_iter()), PropType::Float);
        assert_eq!(infer(["true", "false"].into_iter()), PropType::Bool);
        assert_eq!(infer(["1", "x"].into_iter()), PropType::String);
        assert_eq!(
            coerce(&Cell::Str("a;b".into()), PropType::String, true)
                .unwrap()
                .unwrap(),
            Value::List(Arc::new(vec![
                Value::String("a".into()),
                Value::String("b".into())
            ]))
        );
        assert!(coerce(&Cell::Str("x".into()), PropType::Int, false).is_err());
        // integer cells read as float must be exact, including at the top of the range
        assert!(coerce(&Cell::Int(i64::MAX), PropType::Float, false).is_err());
        assert!(coerce(&Cell::Int(1 << 53), PropType::Float, false).is_ok());
        assert_eq!(
            coerce(&Cell::Float(1.5), PropType::String, false)
                .unwrap()
                .unwrap(),
            Value::String("1.5".into())
        );
        assert_eq!(
            coerce(&Cell::Str(String::new()), PropType::Int, false).unwrap(),
            None
        );
    }
}
