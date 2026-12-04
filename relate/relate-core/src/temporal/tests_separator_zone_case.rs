//! The letter-case tests of the temporal literal grammar: the date-time
//! separator and the zone designator accept their lowercase spellings
//! (the leading `T` designator's own case rule lives in `tests_parse.rs`
//! with the rest of the time-kind literal grammar).

use super::*;

/// The date-time separator and the zone designator accept their
/// lowercase spellings, as the reference engine reads them
/// (live-verified 2026.10.1: `localdatetime('2024-02-29t10:15')` →
/// `2024-02-29T10:15`, `datetime('2024-02-29T10:15z')` →
/// `2024-02-29T10:15Z`, either case in either position, the compact
/// bodies, and the numeric offsets beside a lowercase body) — where this
/// engine rejected both lowercase spellings. The values render in the
/// canonical uppercase spellings, and the reference's own rejections
/// keep theirs: a zone designator on the local kinds, and a trailing
/// tail after the designator, which the found spelling onward now hands
/// to the one offset grammar as its typed rejection — where the
/// uppercase designator's tail was silently dropped before.
#[test]
fn the_date_time_separator_and_zone_designator_accept_lower_case() {
    // The separator, dashed and compact, either case in either position.
    assert_eq!(
        parse_iso("localdatetime", "2024-02-29t10:15")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15"
    );
    assert_eq!(
        parse_iso("localdatetime", "20240229t1015")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15"
    );
    assert_eq!(
        parse_iso("datetime", "2024-02-29t10:15z")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15Z"
    );
    assert_eq!(
        parse_iso("datetime", "2024-02-29T10:15z")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15Z"
    );
    assert_eq!(
        parse_iso("datetime", "2024-02-29t10:15Z")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15Z"
    );
    assert_eq!(
        parse_iso("datetime", "20240229t1015").unwrap().iso_string(),
        "2024-02-29T10:15Z"
    );
    // The zone designator on the `time` kind: colon, compact, and
    // designator-prefixed bodies.
    assert_eq!(parse_iso("time", "10:15z").unwrap().iso_string(), "10:15Z");
    assert_eq!(parse_iso("time", "1015z").unwrap().iso_string(), "10:15Z");
    assert_eq!(parse_iso("time", "T10:15z").unwrap().iso_string(), "10:15Z");
    // A numeric offset follows a lowercase body, dashed and compact.
    assert_eq!(
        parse_iso("datetime", "2024-02-29t10:15-01:00")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15-01:00"
    );
    assert_eq!(
        parse_iso("datetime", "20240229t1015-0130")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15-01:30"
    );
    assert_eq!(
        parse_iso("datetime", "20240229t1015z")
            .unwrap()
            .iso_string(),
        "2024-02-29T10:15Z"
    );
    // The seconds-fraction budget reads its time part through the same
    // separator table: a lowercase body's over-wide fraction is the
    // budget's rejection, not a skipped check.
    assert_eq!(
        parse_iso("localdatetime", "2024-02-29t10:15:30.1234567891")
            .unwrap_err()
            .to_string(),
        "type error: Text cannot be parsed to a LocalDateTime"
    );
    // The local kinds carry no zone in either case.
    assert!(parse_iso("localdatetime", "2024-02-29T10:15z").is_err());
    // A tail after the designator is the offset grammar's rejection,
    // never a silently dropped suffix, in either case.
    assert!(parse_iso("time", "10:15Zjunk").is_err());
    assert!(parse_iso("time", "10:15zjunk").is_err());
    assert!(parse_iso("datetime", "2024-02-29T10:15Zjunk").is_err());
    assert!(parse_iso("datetime", "2024-02-29t10:15zjunk").is_err());
}
