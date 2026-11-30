//! The push side of the typed wire (ADR-0401 §2): engine values encoded as
//! the `{"$type": …, "_value": …}` parameter envelopes the Query API's
//! typed request media type carries — the exact inverse of
//! [`crate::typed_value::decode_value`] — plus Cypher identifier quoting
//! for the entity names interpolated into statement text (labels, types,
//! property keys are identifiers, never values).

use std::collections::BTreeMap;

use relate::{Temporal, Value};
use relate_core::temporal::zone_region;
use relate_core::{PointValue, VectorCoordKind};
use relate_model::identifier::quote_identifier_always;
use relate_model::value::float_text;
use relate_model::Coord;
use serde_json::Value as Json;

use crate::LoadError;

/// The closed vocabulary of wire type tags (the ADR-0181 table the pull
/// decoder matches as strings) — a misspelled tag cannot compile, and
/// the string spelling lives in one place.
#[derive(Clone, Copy)]
enum WireTag {
    Null,
    Boolean,
    Integer,
    Float,
    String,
    List,
    Map,
    Point,
    Uuid,
    Vector,
    Date,
    LocalTime,
    Time,
    LocalDateTime,
    ZonedDateTime,
    OffsetDateTime,
    Duration,
}

impl WireTag {
    fn as_str(self) -> &'static str {
        match self {
            WireTag::Null => "Null",
            WireTag::Boolean => "Boolean",
            WireTag::Integer => "Integer",
            WireTag::Float => "Float",
            WireTag::String => "String",
            WireTag::List => "List",
            WireTag::Map => "Map",
            WireTag::Point => "Point",
            WireTag::Uuid => "UUID",
            WireTag::Vector => "Vector",
            WireTag::Date => "Date",
            WireTag::LocalTime => "LocalTime",
            WireTag::Time => "Time",
            WireTag::LocalDateTime => "LocalDateTime",
            WireTag::ZonedDateTime => "ZonedDateTime",
            WireTag::OffsetDateTime => "OffsetDateTime",
            WireTag::Duration => "Duration",
        }
    }
}

/// The typed-envelope wrapper — the one spelling of the
/// `{"$type": …, "_value": …}` shape this module owns, for both the
/// engine-value path ([`encode_value`]) and the raw-JSON path
/// ([`envelope_rows`]).
fn envelope(tag: WireTag, payload: Json) -> Json {
    serde_json::json!({
        "$type": tag.as_str(),
        "_value": payload,
    })
}

/// A batch of already-encoded write rows as the parameter the Query API
/// expects: the rows travel as a `List` envelope whose elements are
/// `Map` envelopes — containers are enveloped too (verified on Aura: a
/// plain JSON array of envelope objects answers 400, the enveloped form
/// 202).
pub(crate) fn envelope_rows<'a>(batch: impl IntoIterator<Item = &'a Json>) -> Json {
    envelope(
        WireTag::List,
        Json::Array(
            batch
                .into_iter()
                .map(|row| envelope(WireTag::Map, row.clone()))
                .collect(),
        ),
    )
}

/// The VECTOR coordinates' scalar-decimal spelling (ADR-0181 item 6:
/// every coordinate is a decimal string in the declared kind) —
/// [`Coord::text`], the one canonical rendering, with the one refusal
/// ahead of it: the server answers a non-finite coordinate with 22NBG
/// `Invalid vector coordinates` (verified against 2026.10), so it fails
/// here, before the request, like every other unrepresentable value.
fn decimal_string(c: &Coord) -> Result<String, LoadError> {
    match c {
        Coord::F(f) if !f.is_finite() => Err(LoadError::Push(
            "a VECTOR coordinate that is not finite (the Query API rejects NaN and infinite coordinates)"
                .to_string(),
        )),
        _ => Ok(c.text()),
    }
}

/// Encode one engine value as a typed Query API parameter envelope. The
/// inverse of the ADR-0181 tag table: every tag the pull decodes re-encodes
/// to the same tag, so a pushed value keeps its Cypher type on the remote.
/// A value with no parameter representation — an element in property
/// position, or a byte array (statement-scoped, ADR-0327) — fails loudly;
/// there is no silent STRING fallback (LABS-186's rule, mirrored).
pub(crate) fn encode_value(value: &Value) -> Result<Json, LoadError> {
    match value {
        Value::Null => Ok(envelope(WireTag::Null, Json::Null)),
        Value::Bool(b) => Ok(envelope(WireTag::Boolean, Json::Bool(*b))),
        Value::Int(i) => Ok(envelope(WireTag::Integer, Json::String(i.to_string()))),
        Value::Float(f) => Ok(envelope(WireTag::Float, Json::String(float_text(*f)))),
        Value::String(s) => Ok(envelope(WireTag::String, Json::String(s.to_string()))),
        Value::List(items) => {
            let encoded: Vec<Json> = items.iter().map(encode_value).collect::<Result<_, _>>()?;
            Ok(envelope(WireTag::List, Json::Array(encoded)))
        }
        Value::Map(entries) => Ok(envelope(
            WireTag::Map,
            Json::Object(encode_entries(entries, "map entry")?),
        )),
        Value::Temporal(t) => Ok(envelope(temporal_tag(t), Json::String(t.iso_string()))),
        Value::Point(p) => Ok(envelope(WireTag::Point, Json::String(point_ewkt(p)))),
        Value::Uuid(u) => Ok(envelope(WireTag::Uuid, Json::String(relate::uuid_hyphenated(*u)))),
        Value::Vector { coord, coords } => {
            // The packed read (ADR-0706): each coordinate's decimal
            // string, through the one canonical `Coord::text` spelling.
            let coordinates: Vec<Json> = coords
                .iter()
                .map(|c| decimal_string(&c).map(Json::String))
                .collect::<Result<_, _>>()?;
            Ok(envelope(
                WireTag::Vector,
                serde_json::json!({
                    "coordinatesType": query_api_coordinates_type(*coord)?,
                    "coordinates": coordinates,
                }),
            ))
        }
        Value::Bytes(_) => Err(LoadError::Push(
            "a byte array property (the engine's byte array is statement-scoped and cannot be pushed as a property)"
                .to_string(),
        )),
        Value::Node(_) | Value::Relationship(_) | Value::Path(_) => Err(LoadError::Push(format!(
            "a graph element in property position (a {:?})",
            value_kind(value)
        )),
        ),
    }
}

/// Encode a map's entries as one JSON object of typed envelopes — the
/// one per-entry policy both the `Map` value arm (via [`encode_value`])
/// and the property-map path (via [`encode_props`]) consult. The
/// failing entry's key rides the error, labeled by `context`.
fn encode_entries(
    entries: &BTreeMap<String, Value>,
    context: &str,
) -> Result<serde_json::Map<String, Json>, LoadError> {
    let mut encoded = serde_json::Map::new();
    for (key, value) in entries {
        encoded.insert(
            key.clone(),
            encode_value(value).map_err(|e| e.with_context(&format!("{context} {key:?}: ")))?,
        );
    }
    Ok(encoded)
}

/// Encode a property map as one `Map` envelope of typed envelopes, failing
/// with the offending property's key in the message.
pub(crate) fn encode_props(props: &BTreeMap<String, Value>) -> Result<Json, LoadError> {
    encode_entries(props, "property").map(|object| envelope(WireTag::Map, Json::Object(object)))
}

/// The push-side `coordinatesType` spelling: the shared
/// [`VectorCoordKind::query_api_name`] mapping (ADR-0181 item 6's six
/// names — not the engine's canonical coordinate names, which the server
/// answers with 400 `Type INTEGER is not supported.`; verified against
/// 2026.10, only `FLOAT32` agrees in both vocabularies), with the
/// push-specific refusal for the kinds with no wire name: a vector
/// carrying them fails loudly here instead of 400ing on the server.
fn query_api_coordinates_type(kind: VectorCoordKind) -> Result<&'static str, LoadError> {
    kind.query_api_name().ok_or_else(|| {
        LoadError::Push(format!(
            "a VECTOR with {} coordinates (the Query API has no {} coordinatesType)",
            kind.canonical_name(),
            kind.canonical_name()
        ))
    })
}

/// The temporal tag for one engine temporal (the ADR-0181 table's inverse):
/// a named-zone `DATETIME` is `ZonedDateTime`, a fixed-offset one
/// `OffsetDateTime` — both decode back into the engine's one `datetime`
/// kind. The named/offset split is [`zone_region`], the one classification
/// the renderer's bracket rule and Bolt's DateTime vs DateTimeZoneId
/// struct choice already consult (ADR-0325): only an IANA region name
/// renders — and therefore travels — bracketed. Every other zone spelling
/// (`none`, `Z`/`UTC`, a numeric or prefixed fixed offset) renders
/// offset-only and must travel as `OffsetDateTime`, mirroring the server's
/// own emission — its typed response for `RETURN datetime()` (a UTC zone)
/// is `OffsetDateTime …Z` (verified against 2026.10: `ZonedDateTime` with
/// an offset-only `_value` answers HTTP 400).
fn temporal_tag(t: &Temporal) -> WireTag {
    match t {
        Temporal::Date(_) | Temporal::CivilDate { .. } => WireTag::Date,
        Temporal::LocalTime(_) => WireTag::LocalTime,
        Temporal::Time { .. } => WireTag::Time,
        Temporal::LocalDateTime(_) | Temporal::CivilDateTime { .. } => WireTag::LocalDateTime,
        Temporal::DateTime { zone, .. } => zoned_tag(zone.as_deref()),
        Temporal::CivilZoned(fields) => zoned_tag(fields.zone.as_deref()),
        Temporal::Duration { .. } => WireTag::Duration,
    }
}

/// The wire tag of one zoned datetime's zone spelling: `ZonedDateTime`
/// for a named IANA region (the payload that tag demands —
/// `±HH:MM[Zone]` — is exactly what the renderer emits for one),
/// `OffsetDateTime` for every other spelling (see [`temporal_tag`]).
fn zoned_tag(zone: Option<&str>) -> WireTag {
    match zone_region(zone) {
        Some(_) => WireTag::ZonedDateTime,
        None => WireTag::OffsetDateTime,
    }
}

/// The EWKT point spelling the pull decodes (ADR-0181 item 5) — the one
/// emitter beside the parser in [`relate_model::point`].
fn point_ewkt(p: &PointValue) -> String {
    relate_model::point::ewkt(p)
}

/// The value-kind name error messages use (the ADR-0181 tag table's
/// vocabulary, for values that cannot be encoded).
fn value_kind(value: &Value) -> &'static str {
    match value {
        // Bespoke names: Node/Relationship/Path have no wire tag at all,
        // Bytes borrows the pull decoder's own refused-tag name
        // ("Base64", ADR-0181), and Temporal spans seven tags.
        Value::Node(_) => "Node",
        Value::Relationship(_) => "Relationship",
        Value::Path(_) => "Path",
        Value::Bytes(_) => "Base64",
        Value::Temporal(_) => "Temporal",
        // Every other kind's name is the canonical tag table's.
        Value::Null => WireTag::Null.as_str(),
        Value::Bool(_) => WireTag::Boolean.as_str(),
        Value::Int(_) => WireTag::Integer.as_str(),
        Value::Float(_) => WireTag::Float.as_str(),
        Value::String(_) => WireTag::String.as_str(),
        Value::List(_) => WireTag::List.as_str(),
        Value::Map(_) => WireTag::Map.as_str(),
        Value::Point(_) => WireTag::Point.as_str(),
        Value::Uuid(_) => WireTag::Uuid.as_str(),
        Value::Vector { .. } => WireTag::Vector.as_str(),
    }
}

/// Quote one Cypher identifier (label, relationship type, or property key)
/// for interpolation into statement text: backtick-quoted with internal
/// backticks doubled, Neo4j's own escaping. An empty name fails loudly —
/// no identifier is ever interpolated unquoted. Entity names come from the
/// local catalog, not from property values; values are always parameters
/// (ADR-0401 §2).
pub(crate) fn quote_ident(name: &str) -> Result<String, LoadError> {
    if name.is_empty() {
        return Err(LoadError::Push(
            "an empty identifier (label, type, or property key)".to_string(),
        ));
    }
    Ok(quote_identifier_always(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_model::VectorCoords;
    use std::collections::BTreeMap;

    fn round_trips(value: Value) {
        let encoded = encode_value(&value).unwrap_or_else(|e| panic!("{value:?}: {e}"));
        let decoded = crate::typed_value::decode_value(&encoded)
            .unwrap_or_else(|e| panic!("{encoded:?}: {e}"));
        assert_eq!(decoded, value, "via {encoded}");
    }

    fn temporal(kind: &str, iso: &str) -> relate::Temporal {
        relate_core::temporal::parse_iso(kind, iso).unwrap()
    }

    fn vector(kind: relate_core::VectorCoordKind, values: &[Value]) -> Value {
        Value::vector(
            kind,
            relate_core::pack_decoded_values(kind, values).unwrap(),
        )
    }

    /// Every encodable value round-trips through the pull decoder: push's
    /// parameter envelopes are the exact inverse of ADR-0181's tag table.
    #[test]
    fn every_encodable_value_round_trips_through_the_decoder() {
        round_trips(Value::Null);
        round_trips(Value::Bool(true));
        round_trips(Value::Int(-42));
        round_trips(Value::Float(3.5));
        round_trips(Value::Float(1e300));
        round_trips(Value::String("hello".into()));
        round_trips(Value::List(
            vec![Value::Int(1), Value::String("x".into())].into(),
        ));
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), Value::Bool(false));
        map.insert("b".to_string(), Value::Float(1.5));
        round_trips(Value::Map(map.into()));
        for iso in [
            ("date", "2024-05-06"),
            ("localtime", "12:34:56"),
            ("time", "12:34:56+01:00"),
            ("localdatetime", "2024-05-06T12:34:56"),
            ("datetime", "2024-05-06T12:34:56+01:00"),
            ("datetime", "2026-01-15T12:34:56[Europe/Berlin]"),
            ("duration", "P1Y2M3DT4H5M6.5S"),
        ] {
            round_trips(Value::Temporal(temporal(iso.0, iso.1)));
        }
        round_trips(Value::Point(PointValue::cartesian_2d(1.0, 2.5)));
        round_trips(Value::Point(PointValue::cartesian_3d(1.0, 2.5, -3.0)));
        round_trips(Value::Uuid(0x1234u128));
    }

    /// The non-finite float spellings the Query API accepts — `NaN`,
    /// `Infinity`, `-Infinity` (a bare Rust `inf`/`-inf` answers HTTP 400,
    /// verified against 2026.10) — pinned directly because NaN equality is
    /// not a usable round-trip predicate. `str::parse::<f64>` accepts all
    /// three, so the pull decoder round-trips them unchanged.
    #[test]
    fn nonfinite_floats_encode_to_the_query_api_spellings() {
        for (f, expected) in [
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            let encoded = encode_value(&Value::Float(f)).unwrap();
            assert_eq!(encoded["_value"], Json::String(expected.to_string()));
            let text = encoded["_value"].as_str().unwrap();
            // total_cmp: NaN compares equal to itself under the total order.
            assert_eq!(
                text.parse::<f64>().unwrap().total_cmp(&f),
                std::cmp::Ordering::Equal,
                "{expected}"
            );
        }
    }

    /// A VECTOR encodes as the ADR-0181 item 6 object — with the Query
    /// API's closed `coordinatesType` vocabulary, one row per kind — and
    /// decodes back with the declared coordinate kind. The encoder's
    /// names are pinned against the canonical engine names deliberately:
    /// `canonical_name()` spells `INTEGER8`/`INTEGER`/`FLOAT`, which the
    /// server answers with 400 `Type INTEGER is not supported.` (verified
    /// against 2026.10; only FLOAT32 agrees in both vocabularies).
    #[test]
    fn vector_coordinates_type_uses_the_query_api_vocabulary() {
        for (kind, coords, wire_name, wire_coords) in [
            (
                relate_core::VectorCoordKind::Int8,
                VectorCoords::from_int(vec![1, -5, 10]),
                "INT8",
                vec!["1", "-5", "10"],
            ),
            (
                relate_core::VectorCoordKind::Int16,
                VectorCoords::from_int(vec![1, 2]),
                "INT16",
                vec!["1", "2"],
            ),
            (
                relate_core::VectorCoordKind::Int32,
                VectorCoords::from_int(vec![1, 2]),
                "INT32",
                vec!["1", "2"],
            ),
            (
                relate_core::VectorCoordKind::Int64,
                VectorCoords::from_int(vec![1, 2, 3]),
                "INT64",
                vec!["1", "2", "3"],
            ),
            (
                relate_core::VectorCoordKind::Float32,
                VectorCoords::from_f32(vec![0.5, 1.5]),
                "FLOAT32",
                vec!["0.5", "1.5"],
            ),
            (
                relate_core::VectorCoordKind::Float64,
                VectorCoords::from_f64(vec![0.5, -1.25]),
                "FLOAT64",
                vec!["0.5", "-1.25"],
            ),
        ] {
            let value = Value::vector(kind, coords);
            let encoded = encode_value(&value).unwrap();
            assert_eq!(
                encoded,
                serde_json::json!({
                    "$type": "Vector",
                    "_value": {"coordinatesType": wire_name, "coordinates": wire_coords}
                }),
                "{kind:?}"
            );
            assert_eq!(
                crate::typed_value::decode_value(&encoded).unwrap(),
                value,
                "{kind:?}"
            );
        }
    }

    /// One golden envelope per encodable kind, in the exact dialect the
    /// Query API's typed request media type accepts (every spelling below
    /// verified against neo4j 2026.10: the same bodies answer 202, and
    /// each pre-fix divergence answered 400). This is the push side of
    /// ADR-0181's tag table: a new kind or spelling change must update
    /// this table and the server dialect together.
    #[test]
    fn every_kind_encodes_to_the_query_api_dialect() {
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), Value::Bool(false));
        map.insert("b".to_string(), Value::Float(1.5));
        let table = [
            (
                Value::Null,
                serde_json::json!({"$type": "Null", "_value": null}),
            ),
            (
                Value::Bool(true),
                serde_json::json!({"$type": "Boolean", "_value": true}),
            ),
            (
                Value::Int(-42),
                serde_json::json!({"$type": "Integer", "_value": "-42"}),
            ),
            (
                Value::Float(3.5),
                serde_json::json!({"$type": "Float", "_value": "3.5"}),
            ),
            (
                Value::String("hello".into()),
                serde_json::json!({"$type": "String", "_value": "hello"}),
            ),
            (
                Value::List(vec![Value::Int(1), Value::String("x".into())].into()),
                serde_json::json!({"$type": "List", "_value": [
                    {"$type": "Integer", "_value": "1"},
                    {"$type": "String", "_value": "x"}
                ]}),
            ),
            (
                Value::Map(map.into()),
                serde_json::json!({"$type": "Map", "_value": {
                    "a": {"$type": "Boolean", "_value": false},
                    "b": {"$type": "Float", "_value": "1.5"}
                }}),
            ),
            (
                Value::Temporal(temporal("date", "2024-05-06")),
                serde_json::json!({"$type": "Date", "_value": "2024-05-06"}),
            ),
            (
                Value::Temporal(temporal("localtime", "12:34:56")),
                serde_json::json!({"$type": "LocalTime", "_value": "12:34:56"}),
            ),
            (
                Value::Temporal(temporal("time", "12:34:56+01:00")),
                serde_json::json!({"$type": "Time", "_value": "12:34:56+01:00"}),
            ),
            (
                Value::Temporal(temporal("localdatetime", "2024-05-06T12:34:56")),
                serde_json::json!({"$type": "LocalDateTime", "_value": "2024-05-06T12:34:56"}),
            ),
            (
                Value::Temporal(temporal("datetime", "2024-05-06T12:34:56+01:00")),
                serde_json::json!({"$type": "OffsetDateTime", "_value": "2024-05-06T12:34:56+01:00"}),
            ),
            (
                Value::Temporal(temporal("datetime", "2026-01-15T12:34:56[Europe/Berlin]")),
                serde_json::json!({"$type": "ZonedDateTime", "_value": "2026-01-15T12:34:56+01:00[Europe/Berlin]"}),
            ),
            (
                Value::Temporal(temporal("duration", "P1Y2M3DT4H5M6.5S")),
                serde_json::json!({"$type": "Duration", "_value": "P1Y2M3DT4H5M6.5S"}),
            ),
            (
                Value::Point(PointValue::cartesian_2d(1.2, 3.4)),
                serde_json::json!({"$type": "Point", "_value": "SRID=7203;POINT (1.2 3.4)"}),
            ),
            (
                Value::Point(PointValue::cartesian_3d(1.0, 2.0, -3.0)),
                serde_json::json!({"$type": "Point", "_value": "SRID=9157;POINT Z (1.0 2.0 -3.0)"}),
            ),
            (
                Value::Uuid(0x1234u128),
                serde_json::json!({"$type": "UUID", "_value": "00000000-0000-0000-0000-000000001234"}),
            ),
            (
                Value::vector(
                    relate_core::VectorCoordKind::Int8,
                    VectorCoords::from_int(vec![1, -5, 10]),
                ),
                serde_json::json!({"$type": "Vector", "_value":
                    {"coordinatesType": "INT8", "coordinates": ["1", "-5", "10"]}}),
            ),
        ];
        for (value, expected) in table {
            // The expected envelope names the row (every golden row is
            // distinct), so a failure message never needs the engine
            // value's Debug — a Uuid formatted into a message reads as
            // cleartext logging of an identifier to code scanning.
            let encoded = encode_value(&value).unwrap_or_else(|e| panic!("{expected}: {e}"));
            assert_eq!(encoded, expected, "wrong envelope for {expected}");
        }
    }

    /// A zoned datetime whose zone is not an IANA region — `datetime()`
    /// resolves through UTC, and so does any `[UTC]`/`Z` spelling —
    /// travels as `OffsetDateTime` with the offset-only `_value` that tag
    /// demands, mirroring the server's own emission (its typed response
    /// for `RETURN datetime()` is `OffsetDateTime …Z`; a
    /// `ZonedDateTime` envelope with an offset-only `_value` answers
    /// HTTP 400 — verified against 2026.10, the REL8-2530 report). The
    /// wire collapses the zone spelling to its offset, so these are
    /// pinned as envelopes rather than round-trips.
    #[test]
    fn non_iana_zoned_datetimes_travel_as_offset_datetime() {
        for iso in ["2026-01-15T12:34:56Z", "2026-01-15T12:34:56[UTC]"] {
            let value = Value::Temporal(temporal("datetime", iso));
            assert_eq!(
                encode_value(&value).unwrap(),
                serde_json::json!({"$type": "OffsetDateTime", "_value": "2026-01-15T12:34:56Z"}),
                "{iso}"
            );
        }
    }

    /// The two half-precision vector kinds have no Query API
    /// `coordinatesType`, and the server rejects a non-finite coordinate
    /// outright (22NBG `Invalid vector coordinates`) — both fail loudly
    /// here, never as a request.
    #[test]
    fn unrepresentable_vectors_fail_loudly() {
        for kind in [
            relate_core::VectorCoordKind::Float16,
            relate_core::VectorCoordKind::BFloat16,
        ] {
            let value = vector(kind, &[Value::Float(0.5)]);
            let err = encode_value(&value).unwrap_err().to_string();
            assert!(err.contains(kind.canonical_name()), "{err}");
            assert!(err.contains("coordinatesType"), "{err}");
        }
        // A non-finite coordinate is refused at the scalar seam too: the
        // constructors already reject it (VectorCoords::from_f64 panics on
        // `inf`), so this is fail-closed defense — a future constructor
        // change can never let one reach the request the server answers
        // 22NBG.
        for f in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = decimal_string(&Coord::F(f)).unwrap_err().to_string();
            assert!(err.contains("not finite"), "{err}");
        }
    }

    /// Values with no parameter representation fail loudly, never silently
    /// as strings: elements in property position and byte arrays.
    #[test]
    fn unencodable_values_fail_loudly() {
        let db = relate::Database::open(":memory:").unwrap();
        let mut conn = db.connect().unwrap();
        let r = conn.query("CREATE (:P {name: 'x'}) RETURN 1").unwrap();
        drop(r);
        let node = conn.query("MATCH (n:P) RETURN n").unwrap().rows[0][0].clone();
        let err = encode_value(&node).unwrap_err().to_string();
        assert!(err.contains("property position"), "{err}");
        let err = encode_value(&Value::Bytes(vec![1u8].into()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("byte array"), "{err}");
    }

    /// Identifiers quote with backticks doubled; the empty name fails.
    #[test]
    fn identifiers_quote_with_backticks_doubled() {
        assert_eq!(quote_ident("Movie").unwrap(), "`Movie`");
        assert_eq!(quote_ident("weird label").unwrap(), "`weird label`");
        assert_eq!(quote_ident("with`tick").unwrap(), "`with``tick`");
        assert_eq!(quote_ident("n.name").unwrap(), "`n.name`");
        assert!(quote_ident("").is_err());
    }

    /// Property maps encode as one object of envelopes, and the failing
    /// property's key is in the message.
    #[test]
    fn property_maps_carry_the_offending_key() {
        let mut props = BTreeMap::new();
        props.insert("ok".to_string(), Value::Int(1));
        // The property map is itself a Map envelope (every container in a
        // typed request body is).
        assert_eq!(
            encode_props(&props).unwrap(),
            serde_json::json!({
                "$type": "Map",
                "_value": {"ok": {"$type": "Integer", "_value": "1"}}
            })
        );
        props.insert("blob".to_string(), Value::Bytes(vec![].into()));
        let err = encode_props(&props).unwrap_err().to_string();
        assert!(err.contains("\"blob\""), "{err}");
        assert!(err.contains("byte array"), "{err}");
    }
}
