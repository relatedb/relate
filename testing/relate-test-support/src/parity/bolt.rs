//! The Bolt normalizer (ADR-1054): a decoded PackStream value reduced to the
//! comparison's [`Val`], applying only the value encoding
//! `docs/api/bolt/spec.md` documents (PackStream Null, Boolean, Integer,
//! Float, String, List and Map; its "Result value struct encoding" section
//! covers the structures and Bytes, which this slice does not normalize).
//!
//! A value class not normalized is a refusal that names it, never a guess:
//! the scenario must say it is deferred on Bolt instead.

use super::val::Val;
use relate_bolt::packstream::Pack;
use std::collections::BTreeMap;

/// One decoded PackStream value as the comparison's value.
pub fn val_from_pack(pack: &Pack) -> Result<Val, String> {
    Ok(match pack {
        Pack::Null => Val::Null,
        Pack::Bool(b) => Val::Bool(*b),
        Pack::Int(i) => Val::Int(*i),
        Pack::Float(f) => Val::float(*f),
        Pack::String(s) => Val::Str(s.clone()),
        Pack::List(items) => Val::List(items.iter().map(val_from_pack).collect::<Result<_, _>>()?),
        Pack::Map(entries) => Val::Map(
            entries
                .iter()
                .map(|(key, value)| match key {
                    Pack::String(key) => Ok((key.clone(), val_from_pack(value)?)),
                    other => Err(format!("a PackStream map key must be a String, got {other:?}")),
                })
                .collect::<Result<BTreeMap<_, _>, String>>()?,
        ),
        Pack::Struct { tag, .. } => {
            return Err(format!(
                "PackStream structure 0x{tag:02X} (graph, temporal or point value) is not normalized in this slice"
            ))
        }
        Pack::Bytes(_) => return Err("PackStream Bytes is not normalized in this slice".into()),
    })
}

/// The RECORD values of a PULL, row by row.
pub fn records_to_rows(records: &[Vec<Pack>]) -> Result<Vec<Vec<Val>>, String> {
    records
        .iter()
        .map(|row| row.iter().map(val_from_pack).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(text: &str) -> Pack {
        Pack::String(text.into())
    }

    #[test]
    fn values_that_differ_stay_different_after_normalizing() {
        let v = |p: Pack| val_from_pack(&p).unwrap();
        assert_ne!(
            v(Pack::Int(1)),
            v(Pack::Float(1.0)),
            "an integer is not a float"
        );
        assert_ne!(v(Pack::Null), v(s("null")));
        assert_ne!(v(Pack::Int(1)), v(s("1")));
        assert_ne!(
            v(Pack::List(vec![Pack::Int(1), Pack::Int(2)])),
            v(Pack::List(vec![Pack::Int(2), Pack::Int(1)])),
            "list order is part of the value"
        );
        let with_null = Pack::Map(vec![(s("a"), Pack::Null)]);
        assert_ne!(
            v(with_null),
            v(Pack::Map(vec![])),
            "null is not an absent key"
        );
        assert_ne!(v(s("\u{e9}")), v(s("e\u{301}")), "no string normalization");
        assert_ne!(Val::float(0.0), v(Pack::Float(-0.0)));
        assert_eq!(v(Pack::Int(i64::MIN)), Val::Int(i64::MIN));
    }

    #[test]
    fn a_map_is_keyed_and_its_key_order_is_not_part_of_the_value() {
        let a = Pack::Map(vec![(s("b"), Pack::Int(2)), (s("a"), Pack::Int(1))]);
        let b = Pack::Map(vec![(s("a"), Pack::Int(1)), (s("b"), Pack::Int(2))]);
        assert_eq!(val_from_pack(&a).unwrap(), val_from_pack(&b).unwrap());
    }

    #[test]
    fn a_class_not_normalized_is_refused_by_name() {
        let err = val_from_pack(&Pack::Struct {
            tag: 0x4E,
            fields: vec![],
        })
        .unwrap_err();
        assert!(err.contains("0x4E"), "{err}");
        assert!(val_from_pack(&Pack::Bytes(vec![1]))
            .unwrap_err()
            .contains("Bytes"));
        assert!(val_from_pack(&Pack::Map(vec![(Pack::Int(1), Pack::Null)]))
            .unwrap_err()
            .contains("map key"));
        // A refusal nested inside a list is still a refusal.
        assert!(val_from_pack(&Pack::List(vec![Pack::Bytes(vec![])])).is_err());
    }

    #[test]
    fn records_keep_row_and_column_order() {
        let rows =
            records_to_rows(&[vec![Pack::Int(1), s("x")], vec![Pack::Int(2), s("y")]]).unwrap();
        assert_eq!(rows[1], vec![Val::Int(2), Val::Str("y".into())]);
        assert_eq!(rows.len(), 2);
    }
}
