//! The normalized value every surface's rows are reduced to (ADR-1054).
//!
//! Each surface's normalizer applies only that surface's documented value
//! encoding and lands here. The variants keep every distinction the
//! comparison must not lose: an integer and a float of the same magnitude
//! are different values, null is a value (never an absent key), a list keeps
//! its order, a map is keyed (key order is not part of a Cypher map, so the
//! map form is sorted by key).

use serde_json::{json, Value as Json};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Val {
    Null,
    Bool(bool),
    Int(i64),
    /// The float's canonical spelling: `{:?}` of the finite `f64`, or
    /// `NaN`, `Infinity`, `-Infinity`. A string, so equality is exact and
    /// `1.0` never meets `1`.
    Float(String),
    Str(String),
    List(Vec<Val>),
    Map(BTreeMap<String, Val>),
}

impl Val {
    pub fn float(f: f64) -> Self {
        if f.is_nan() {
            Val::Float("NaN".into())
        } else if f.is_infinite() {
            Val::Float(if f > 0.0 { "Infinity" } else { "-Infinity" }.into())
        } else {
            Val::Float(format!("{f:?}"))
        }
    }

    /// The plain-JSON form HTTP and the MCP wire envelope both document: a
    /// JSON integer is an integer, a number with a fraction or exponent is a
    /// float, an object is a map, an array a list. Both surfaces' specs
    /// document this one encoding; a surface whose encoding differs gets its
    /// own normalizer.
    pub fn from_plain_json(json: &Json) -> Self {
        match json {
            Json::Null => Val::Null,
            Json::Bool(b) => Val::Bool(*b),
            Json::Number(n) => match n.as_i64() {
                Some(i) if !n.is_f64() => Val::Int(i),
                _ => Val::float(n.as_f64().expect("a JSON number is a float or an integer")),
            },
            Json::String(s) => Val::Str(s.clone()),
            Json::Array(items) => Val::List(items.iter().map(Val::from_plain_json).collect()),
            Json::Object(map) => Val::Map(
                map.iter()
                    .map(|(k, v)| (k.clone(), Val::from_plain_json(v)))
                    .collect(),
            ),
        }
    }

    /// The reference-file form: a tagged array, so a reader in any language
    /// keeps the integer/float/null distinctions.
    pub fn to_json(&self) -> Json {
        match self {
            Val::Null => json!(["null"]),
            Val::Bool(b) => json!(["bool", b]),
            Val::Int(i) => json!(["int", i.to_string()]),
            Val::Float(f) => json!(["float", f]),
            Val::Str(s) => json!(["str", s]),
            Val::List(items) => json!(["list", items.iter().map(Val::to_json).collect::<Vec<_>>()]),
            Val::Map(map) => {
                let object: serde_json::Map<String, Json> =
                    map.iter().map(|(k, v)| (k.clone(), v.to_json())).collect();
                json!(["map", object])
            }
        }
    }

    pub fn from_json(json: &Json) -> Result<Self, String> {
        let array = json
            .as_array()
            .ok_or_else(|| format!("not a tagged value: {json}"))?;
        let tag = array.first().and_then(Json::as_str).ok_or("missing tag")?;
        let body = array.get(1);
        let text = || {
            body.and_then(Json::as_str)
                .ok_or_else(|| format!("{tag}: want a string"))
        };
        Ok(match tag {
            "null" => Val::Null,
            "bool" => Val::Bool(body.and_then(Json::as_bool).ok_or("bool: want a bool")?),
            "int" => Val::Int(text()?.parse().map_err(|e| format!("int: {e}"))?),
            "float" => Val::Float(text()?.to_string()),
            "str" => Val::Str(text()?.to_string()),
            "list" => Val::List(
                body.and_then(Json::as_array)
                    .ok_or("list: want an array")?
                    .iter()
                    .map(Val::from_json)
                    .collect::<Result<_, _>>()?,
            ),
            "map" => Val::Map(
                body.and_then(Json::as_object)
                    .ok_or("map: want an object")?
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), Val::from_json(v)?)))
                    .collect::<Result<_, String>>()?,
            ),
            other => return Err(format!("unknown tag {other}")),
        })
    }

    /// A short rendering for a divergence message.
    pub fn show(&self) -> String {
        self.to_json().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_that_differ_stay_different() {
        assert_ne!(Val::Int(1), Val::float(1.0));
        assert_ne!(Val::Null, Val::Str("null".into()));
        assert_ne!(Val::Null, Val::List(vec![]));
        assert_ne!(
            Val::List(vec![Val::Int(1), Val::Int(2)]),
            Val::List(vec![Val::Int(2), Val::Int(1)])
        );
        assert_ne!(Val::float(0.0), Val::float(-0.0));
        assert_ne!(Val::Str("1".into()), Val::Int(1));
        // A map with a null member is not a map without the key.
        let with_null = Val::Map([("a".to_string(), Val::Null)].into());
        assert_ne!(with_null, Val::Map(BTreeMap::new()));
    }

    #[test]
    fn the_plain_json_reading_keeps_different_values_different() {
        let v = |text: &str| Val::from_plain_json(&serde_json::from_str(text).unwrap());
        assert_ne!(v("1"), v("1.0"), "an integer is not a float");
        assert_ne!(v("null"), v("\"null\""));
        assert_ne!(v("{\"a\":null}"), v("{}"), "null is not an absent key");
        assert_ne!(v("[1,2]"), v("[2,1]"), "list order is part of the value");
        assert_ne!(v("1"), v("\"1\""));
        assert_eq!(v("9223372036854775807"), Val::Int(i64::MAX));
    }

    #[test]
    fn the_reference_form_round_trips() {
        let value = Val::Map(
            [
                (
                    "l".to_string(),
                    Val::List(vec![Val::Int(i64::MIN), Val::float(2.5), Val::Null]),
                ),
                ("s".to_string(), Val::Str("x".into())),
                ("b".to_string(), Val::Bool(false)),
            ]
            .into(),
        );
        assert_eq!(Val::from_json(&value.to_json()).unwrap(), value);
        assert!(Val::from_json(&json!(["wat"])).is_err());
    }

    #[test]
    fn float_spellings_are_exact() {
        assert_eq!(Val::float(1.0), Val::Float("1.0".into()));
        assert_eq!(Val::float(f64::NAN), Val::Float("NaN".into()));
        assert_eq!(
            Val::float(f64::NEG_INFINITY),
            Val::Float("-Infinity".into())
        );
    }
}
