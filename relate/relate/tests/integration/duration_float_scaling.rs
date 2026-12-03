//! Duration float scaling follows the reference engine's per-component
//! `double` chain (`DurationValue.approximate`): every stored component
//! scaled as one `double`, each tier's fraction cascaded into the next
//! smaller unit, whole parts truncated by the `long` cast. Scaling the
//! stored nanosecond total as one `double` rounded it above 2^53
//! nanoseconds (`duration('PT1H') * 1.0E15` answered
//! `PT999999999999999H57M7.932872704S`) and skipped the cascade's
//! last-nanosecond perturbations. Every expected string is live-pinned
//! against Neo4j 2026.11.

use crate::common;

use common::{connection, text};

#[test]
fn duration_float_scaling_matches_the_reference() {
    let mut conn = connection();
    for (query, expected) in [
        // The month-fraction cascade perturbs the last nanosecond…
        (
            "RETURN toString(duration('P-54Y-1M-28DT-10H-15M-30.5S') * 1.5) AS d",
            "P-81Y-1M-57DT-20H-37M-48.750000001S",
        ),
        // …or lands exactly, by the same chain.
        (
            "RETURN toString(duration('P-81Y-1M-57DT-20H-37M-48.5S') * 1.5) AS d",
            "P-121Y-7M-100DT-48H-11M-15.75S",
        ),
        // Seconds scale in seconds: the exact 3.6e18, never a rounded
        // nanosecond total.
        (
            "RETURN toString(duration('PT1H') * 1.0E15) AS d",
            "PT1000000000000000H",
        ),
        (
            "RETURN toString(duration.between(time('10:15:30+02:00'), time('00:00Z')) * 10000000000.0) AS d",
            "PT-82583333333H-20M",
        ),
        // Shapes the engines already agreed on stay put.
        (
            "RETURN toString(duration('PT1S') * 3.5) AS d",
            "PT3.5S",
        ),
        (
            "RETURN toString(duration('PT1M') * 0.1) AS d",
            "PT6S",
        ),
        (
            "RETURN toString(duration('PT1H') * 10000000000.0) AS d",
            "PT10000000000H",
        ),
        // Reversed operand order takes the same arm.
        (
            "RETURN toString(1.5 * duration('P-54Y-1M-28DT-10H-15M-30.5S')) AS d",
            "P-81Y-1M-57DT-20H-37M-48.750000001S",
        ),
    ] {
        assert_eq!(text(&mut conn, query), expected, "{query}");
    }
}
