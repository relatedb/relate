//! The OPFS number admission and the count-checked write retry loop, with the
//! count-checked single read: plain Rust, no JavaScript, so they compile and
//! are unit-tested natively. The `slot` module is the wasm glue over them;
//! the policy and its wording live only here.

use relate::Error;

/// The largest integer a JavaScript number holds exactly (2^53 - 1).
const SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

/// 2^64 as an f64: the first value that no longer fits a `u64`.
const U64_LIMIT: f64 = 18_446_744_073_709_551_616.0;

/// The one admission policy for a number OPFS reports: finite, non-negative,
/// integral and at most `max`. A fractional or out-of-range number is `None`,
/// never truncated or clamped into a value the engine then acts on.
///
/// The bound is enforced in `u64` space: converting `max` to f64 rounds
/// above 2^53 and would admit values past it.
fn admitted_integer(n: f64, max: u64) -> Option<u64> {
    (n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n < U64_LIMIT)
        .then_some(n as u64)
        .filter(|&admitted| admitted <= max)
}

/// A length the call named by `op` reported, admitted to the safe-integer
/// range, or the typed storage error naming the call and the value.
pub(super) fn checked_len(n: f64, op: &str) -> relate::Result<u64> {
    admitted_integer(n, SAFE_INTEGER).ok_or_else(|| {
        Error::storage(format!(
            "OPFS {op} reported a length this engine cannot store: {n}"
        ))
    })
}

/// An integer a JavaScript `prepare` result carries under `key`, admitted to
/// the `u32` range.
pub(super) fn checked_u32(n: f64, key: &str) -> relate::Result<u32> {
    admitted_integer(n, u64::from(u32::MAX))
        .map(|n| n as u32)
        .ok_or_else(|| {
            Error::storage(format!(
                "OPFS {key} is not an integer this engine can store: {n}"
            ))
        })
}

/// An offset as the JavaScript number OPFS takes, within the safe-integer
/// range.
pub(super) fn as_safe(n: u64) -> relate::Result<f64> {
    if n > SAFE_INTEGER {
        Err(Error::storage(
            "OPFS offset exceeds the JavaScript safe integer range",
        ))
    } else {
        Ok(n as f64)
    }
}

/// The byte count an OPFS `read`/`write` reports, checked against the bytes
/// the call was offered: a count past the buffer is a typed storage error,
/// never a slice index. A browser can over-report (Chromium returned
/// `2^32 - 8` from `write()` after a partial write near quota), and slicing
/// with it panics the engine and ends the instance.
fn granted_len(count: f64, offered: usize, op: &str) -> relate::Result<usize> {
    admitted_integer(count, offered as u64)
        .map(|n| n as usize)
        .ok_or_else(|| {
            Error::storage(format!(
                "OPFS {op} reported {count} bytes for a {offered}-byte buffer"
            ))
        })
}

/// Write every byte of `buf` at `at` through `write`, which performs one OPFS
/// call at the admitted offset (the JavaScript number OPFS takes) and answers
/// the count it reports; partial writes continue from where the last stopped.
pub(super) fn write_all_with(
    mut at: u64,
    mut buf: &[u8],
    mut write: impl FnMut(f64, &[u8]) -> relate::Result<f64>,
) -> relate::Result<()> {
    while !buf.is_empty() {
        let n = granted_len(write(as_safe(at)?, buf)?, buf.len(), "write")?;
        if n == 0 {
            return Err(Error::storage("OPFS write made no progress"));
        }
        at += n as u64;
        buf = &buf[n..];
    }
    Ok(())
}

/// One OPFS read into `buf` through `read`, which is handed the admitted
/// offset for `at` and answers the count it reports.
pub(super) fn read_with(
    at: u64,
    buf: &mut [u8],
    read: impl FnOnce(f64, &mut [u8]) -> relate::Result<f64>,
) -> relate::Result<usize> {
    let offered = buf.len();
    granted_len(read(as_safe(at)?, buf)?, offered, "read")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_admits_integers_up_to_the_maximum_only() {
        assert_eq!(admitted_integer(0.0, 7), Some(0));
        assert_eq!(admitted_integer(7.0, 7), Some(7));
        assert_eq!(admitted_integer(8.0, 7), None);
        assert_eq!(admitted_integer(3.5, 7), None);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert_eq!(admitted_integer(bad, 7), None, "{bad}");
        }
    }

    #[test]
    fn the_bound_is_enforced_in_u64_space_above_2_pow_53() {
        // `(2^53 + 3) as f64` rounds up to `2^53 + 4`: an f64 comparison would
        // admit a value past the bound.
        let max = (1_u64 << 53) + 3;
        assert_eq!(
            admitted_integer(((1_u64 << 53) + 2) as f64, max),
            Some((1_u64 << 53) + 2)
        );
        assert_eq!(admitted_integer(((1_u64 << 53) + 4) as f64, max), None);
        // The top of the u64 range: 2^63 fits, 2^64 does not saturate into it.
        assert_eq!(
            admitted_integer((1_u64 << 63) as f64, u64::MAX),
            Some(1_u64 << 63)
        );
        assert_eq!(admitted_integer(U64_LIMIT, u64::MAX), None);
    }

    #[test]
    fn a_length_past_the_safe_integer_range_names_the_call_and_the_value() {
        let msg = checked_len((SAFE_INTEGER + 1) as f64, "size")
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("OPFS size reported a length this engine cannot store"),
            "{msg}"
        );
        assert_eq!(
            checked_len(SAFE_INTEGER as f64, "size").unwrap(),
            SAFE_INTEGER
        );
    }

    #[test]
    fn a_prepare_integer_is_admitted_to_u32_with_its_own_wording() {
        assert_eq!(checked_u32(7.0, "slots").unwrap(), 7);
        assert_eq!(checked_u32(f64::from(u32::MAX), "slots").unwrap(), u32::MAX);
        for bad in [-1.0, 1.5, f64::from(u32::MAX) + 1.0, f64::NAN] {
            let msg = checked_u32(bad, "slots").unwrap_err().to_string();
            assert!(
                msg.contains(&format!(
                    "OPFS slots is not an integer this engine can store: {bad}"
                )),
                "{msg}"
            );
        }
    }

    #[test]
    fn an_offset_past_the_safe_integer_range_is_refused() {
        assert_eq!(as_safe(SAFE_INTEGER).unwrap(), SAFE_INTEGER as f64);
        let msg = as_safe(SAFE_INTEGER + 1).unwrap_err().to_string();
        assert!(
            msg.contains("OPFS offset exceeds the JavaScript safe integer range"),
            "{msg}"
        );
    }

    #[test]
    fn a_count_within_the_buffer_is_granted() {
        assert_eq!(granted_len(0.0, 4, "write").unwrap(), 0);
        assert_eq!(granted_len(4.0, 4, "write").unwrap(), 4);
    }

    #[test]
    fn a_count_past_the_buffer_is_a_typed_error_naming_both_lengths() {
        for op in ["write", "read"] {
            let msg = granted_len(5.0, 4, op).unwrap_err().to_string();
            assert!(
                msg.contains(&format!("OPFS {op} reported 5 bytes for a 4-byte buffer")),
                "{msg}"
            );
        }
    }

    #[test]
    fn a_count_that_is_not_a_length_is_refused() {
        // A fractional report is refused, not truncated to the whole bytes
        // below it.
        for bad in [
            f64::NAN,
            f64::INFINITY,
            -1.0,
            3.5,
            (SAFE_INTEGER + 1) as f64,
        ] {
            assert!(granted_len(bad, 4, "write").is_err(), "{bad}");
        }
    }

    #[test]
    fn write_all_continues_after_a_partial_write() {
        let mut calls = Vec::new();
        write_all_with(10, b"abcdef", |at, buf| {
            calls.push((at, buf.to_vec()));
            Ok(if calls.len() == 1 {
                2.0
            } else {
                buf.len() as f64
            })
        })
        .unwrap();
        assert_eq!(
            calls,
            vec![(10.0, b"abcdef".to_vec()), (12.0, b"cdef".to_vec())]
        );
    }

    #[test]
    fn write_all_refuses_an_over_reported_count_instead_of_slicing_past_the_buffer() {
        // The tailchain repro: Chromium reported 2^32 - 8 after a partial
        // write near quota; `byteLength + 1` hits the same slice.
        for reported in [5.0, 4_294_967_288.0] {
            let msg = write_all_with(0, b"abcd", |_, _| Ok(reported))
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains(&format!(
                    "OPFS write reported {reported} bytes for a 4-byte buffer"
                )),
                "{msg}"
            );
        }
    }

    #[test]
    fn write_all_still_refuses_a_write_that_makes_no_progress() {
        let msg = write_all_with(0, b"ab", |_, _| Ok(0.0))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("no progress"), "{msg}");
    }

    #[test]
    fn read_refuses_an_over_reported_count_and_passes_a_short_one() {
        let mut buf = [0u8; 4];
        assert_eq!(read_with(0, &mut buf, |_, _| Ok(3.0)).unwrap(), 3);
        assert_eq!(read_with(0, &mut buf, |_, _| Ok(0.0)).unwrap(), 0);
        for reported in [5.0, 4_294_967_288.0] {
            let msg = read_with(0, &mut buf, |_, _| Ok(reported))
                .unwrap_err()
                .to_string();
            assert!(msg.contains("OPFS read reported"), "{msg}");
        }
    }
}
