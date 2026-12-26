//! The one-pass parameter decode behind [`params_from_json`](super::params_from_json).
//!
//! The tree route (`serde_json::Value`, then `CypherValue`, then the engine
//! `Value`) keeps all three trees alive at once: about 240 B per integer of a
//! large list parameter, which a wasm instance's linear memory cannot absorb
//! (a 79 MB `paramsJson` trapped the instance). This route deserializes the
//! text straight into the engine `Value`, so the only tree that exists is the
//! one the query binds.
//!
//! It decodes the plain parameter dialect only: every object is an ordinary
//! map (no `__type` tag is read), numbers are `i64` or `f64`. It reports no
//! error text of its own. Any failure (syntax, an integer past `i64`,
//! recursion limit, a depth refusal) returns `None` and the caller re-runs the
//! tree route over the same text, so an error message has one author, the
//! tree route, and this route only ever changes how much memory a success
//! costs. `tests` pins equality of the two over generated documents.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::Value;

/// Decode `text` (a JSON object) into the parameter map in one pass, or
/// `None` when the tree route must judge it.
pub(super) fn params_one_pass(text: &str) -> Option<BTreeMap<String, Value>> {
    let mut de = serde_json::Deserializer::from_str(text);
    let params = de.deserialize_map(Params).ok()?;
    de.end().ok()?;
    Some(params)
}

/// The top-level object: one engine value per parameter, each held to the
/// depth cap as the tree route's per-entry fold holds it.
struct Params;

impl<'de> Visitor<'de> for Params {
    type Value = BTreeMap<String, Value>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut params = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value_seed(Node)?;
            value
                .check_depth()
                .map_err(<A::Error as serde::de::Error>::custom)?;
            params.insert(key, value);
        }
        Ok(params)
    }
}

/// One JSON value to one engine value.
struct Node;

impl<'de> DeserializeSeed<'de> for Node {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
        de.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, b: bool) -> Result<Value, E> {
        Ok(Value::Bool(b))
    }

    fn visit_i64<E>(self, i: i64) -> Result<Value, E> {
        Ok(Value::Int(i))
    }

    // An integer past `i64` is the tree route's typed refusal (it names the
    // parameter): `None` hands it there, so the text is discarded and the
    // shared constant is still the one author of the refusal.
    fn visit_u64<E: serde::de::Error>(self, u: u64) -> Result<Value, E> {
        i64::try_from(u)
            .map(Value::Int)
            .map_err(|_| E::custom(relate_model::serde_value::INTEGER_OUT_OF_RANGE))
    }

    fn visit_f64<E>(self, f: f64) -> Result<Value, E> {
        Ok(Value::Float(f))
    }

    fn visit_str<E>(self, s: &str) -> Result<Value, E> {
        Ok(Value::String(s.into()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Node)? {
            items.push(item);
        }
        Ok(Value::List(items.into()))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            entries.push((key, map.next_value_seed(Node)?));
        }
        Ok(Value::map(
            entries.into_iter().collect::<relate_core::ValueMap>(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binding::params_from_tree;
    use relate_test_support::rng::Rng;

    /// Documents over every scalar kind, nesting, duplicate keys and
    /// `__type` maps, drawn from the workspace's one seeded generator.
    fn scalar(rng: &mut Rng) -> String {
        match rng.below(12) {
            0 => "null".into(),
            1 => "true".into(),
            2 => "false".into(),
            3 => (rng.next_u64() as i64).to_string(),
            4 => format!("{:.6}", rng.next_u64() as f64 / 1e9),
            5 => format!("{}e{}", rng.below(99), rng.below(40)),
            6 => "-0.0".into(),
            7 => r#""héllo \"q\" é\n""#.into(),
            8 => i64::MIN.to_string(),
            9 => i64::MAX.to_string(),
            10 => format!("-{}", u64::MAX),
            _ => r#""""#.into(),
        }
    }

    fn value(rng: &mut Rng, depth: u32) -> String {
        if depth == 0 || rng.below(3) == 0 {
            return scalar(rng);
        }
        let n = rng.below(5);
        if rng.below(2) == 0 {
            let items: Vec<_> = (0..n).map(|_| value(rng, depth - 1)).collect();
            format!("[{}]", items.join(","))
        } else {
            let keys = ["a", "b", "__type", "a", "k\u{e9}y", ""];
            let items: Vec<_> = (0..n)
                .map(|_| format!("\"{}\":{}", rng.pick(&keys), value(rng, depth - 1)))
                .collect();
            format!("{{{}}}", items.join(","))
        }
    }

    /// Whatever the one-pass route accepts, the tree route accepts with the
    /// same map; and it declines only what the tree route refuses.
    fn agrees(text: &str) {
        let tree = params_from_tree(text);
        match (params_one_pass(text), tree) {
            (Some(fast), Ok(tree)) => assert_eq!(fast, tree, "{text}"),
            (None, Err(_)) => {}
            (Some(_), Err(e)) => panic!("one-pass accepted what the tree refuses ({e}): {text}"),
            (None, Ok(_)) => panic!("one-pass declined a document the tree accepts: {text}"),
        }
    }

    #[test]
    fn the_two_routes_agree_over_generated_documents() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..20_000 {
            let doc = format!(
                "{{\"p\":{},\"q\":{}}}",
                value(&mut rng, 5),
                value(&mut rng, 3)
            );
            agrees(&doc);
        }
    }

    #[test]
    fn the_two_routes_agree_at_the_edges() {
        for doc in [
            "{}",
            r#"{"a":1,"a":2}"#,
            r#"{"b":{"x":1,"x":2,"y":[]},"a":[[],[[]]]}"#,
            r#"{"n":18446744073709551615}"#,
            r#"{"n":-9223372036854775809}"#,
            r#"{"n":1e999}"#,
            r#"{"n":[1,2,}"#,
            r#"{"n":1} trailing"#,
            "[1]",
            "1",
            "",
            r#"{"__type":"point","x":1}"#,
            r#"{"p":{"__type":"point","x":1.5,"y":2}}"#,
        ] {
            agrees(doc);
        }
        // Past serde_json's recursion limit, and just inside it.
        let deep = |n: usize| format!("{{\"p\":{}1{}}}", "[".repeat(n), "]".repeat(n));
        agrees(&deep(100));
        agrees(&deep(200));
    }
}
