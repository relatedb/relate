//! Shared builders for the value tree's test modules: one
//! pair-to-`Value::Map` constructor, so the display, semantics and
//! ordering pins build their map inputs through the same spelling.

use std::collections::BTreeMap;

use super::Value;

pub(crate) fn value_map(pairs: &[(&str, Value)]) -> Value {
    Value::map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}
