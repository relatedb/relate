//! The civil tags in the record: a string the civil pack accepts is stored
//! as its fixed-width pack, every other string stays a plain string, and
//! either reads back as the exact original bytes.

use proptest::prelude::*;
use relate_core::Value;

use super::*;

fn encode_one(s: &str) -> Box<[u8]> {
    encode([(1, &Value::String(s.into()))]).unwrap()
}

fn tag_of(bytes: &[u8]) -> u8 {
    // header, count, one key, then the tag byte
    bytes[3]
}

#[test]
fn civil_strings_take_the_civil_tags_and_the_rest_stay_strings() {
    for (s, tag, width) in [
        ("2010-03-13", TAG_DATE, 3),
        ("2010-03-13T10:11:12.123", TAG_DATETIME, 8),
        ("2010-03-13 10:11:12", TAG_DATETIME, 8),
        ("2010-03-13T10:11:12.5+05:30", TAG_DATETIME_OFFSET, 10),
        ("2010-03-13T10:11:12Z", TAG_DATETIME_OFFSET, 10),
        ("2010-02-30", TAG_STR, 0),
        ("hello", TAG_STR, 0),
    ] {
        let bytes = encode_one(s);
        assert_eq!(tag_of(&bytes), tag, "{s}");
        if width > 0 {
            // header + count + key + tag + offset + payload
            assert_eq!(bytes.len(), 5 + width, "{s}");
        }
        let view = RecordView::new(&bytes);
        assert!(matches!(view.get(1), Some(ValueRef::Str(r)) if &*r == s));
    }
}

fn civil_like() -> impl Strategy<Value = String> {
    prop_oneof![
        "[0-9]{4}-[0-9]{2}-[0-9]{2}",
        "[0-9]{4}-[01][0-9]-[0-3][0-9][ T][0-2][0-9]:[0-5][0-9]:[0-5][0-9](\\.[0-9]{1,3})?",
        "[0-9]{4}-[01][0-9]-[0-3][0-9]T[0-2][0-9]:[0-5][0-9]:[0-5][0-9](\\.[0-9]{1,3})?(Z|[+-][01][0-9]:?[0-5][0-9])",
        ".{0,40}",
    ]
}

proptest! {
    #[test]
    fn date_shaped_and_other_strings_round_trip_byte_identically(
        strings in proptest::collection::vec(civil_like(), 0..10)
    ) {
        let map: Vec<(u32, Value)> = strings
            .iter()
            .enumerate()
            .map(|(i, s)| (i as u32, Value::String(s.as_str().into())))
            .collect();
        let bytes = encode(map.iter().map(|(k, v)| (*k, v))).unwrap();
        let view = RecordView::new(&bytes);
        for (k, s) in strings.iter().enumerate() {
            match view.get(k as u32).unwrap() {
                ValueRef::Str(r) => prop_assert_eq!(r.as_bytes(), s.as_bytes()),
                _ => prop_assert!(false, "a string must read as a string"),
            }
        }
        let back: Vec<(u32, Value)> = view.iter().map(|(k, v)| (k, v.to_owned())).collect();
        prop_assert_eq!(back, map);
    }
}
