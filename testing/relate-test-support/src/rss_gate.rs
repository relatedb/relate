//! The verdict of a process peak-RSS gate: a ratio against the memory the
//! process holds, with a failure message that says what to do.
//!
//! A peak-RSS gate is calibrated on named hosts and its peak varies run to
//! run, so a red run on another host is a calibration question before it is
//! a regression. The caller passes its own calibration text; this module owns
//! only the shape of the message.

/// `Ok(ratio)` when `peak <= bound * held`; otherwise an `Err` naming the
/// ratio, the bound, the host (OS/arch), `calibration`, and what to do (rerun
/// once; never widen the bound). A zero `held` is an `Err` too: no ratio
/// exists, and a gate that holds nothing measured nothing.
pub fn peak_rss_verdict(
    peak: u64,
    held: u64,
    bound: f64,
    calibration: &str,
) -> Result<f64, String> {
    if held == 0 {
        return Err(format!(
            "the gate held 0 bytes, so no peak/held ratio exists (peak RSS {peak} B): the setup measured nothing"
        ));
    }
    let ratio = peak as f64 / held as f64;
    if peak as f64 <= bound * held as f64 {
        return Ok(ratio);
    }
    Err(format!(
        "peak RSS {peak} B is {ratio:.3}x the held steady state {held} B, above the {bound:.1}x bound, \
         on {}/{}. Calibration: {calibration}. Peak RSS varies run to run, so rerun once: a ratio \
         just above the bound on a loaded or memory-pressured host is noise, a repeatable one is a \
         retention regression. Do not widen the bound.",
        std::env::consts::OS,
        std::env::consts::ARCH
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ratio_within_the_bound_passes() {
        assert_eq!(peak_rss_verdict(200, 100, 2.0, "x"), Ok(2.0));
        assert_eq!(peak_rss_verdict(150, 100, 2.0, "x"), Ok(1.5));
    }

    #[test]
    fn a_ratio_beyond_the_bound_names_ratio_bound_host_calibration_and_the_action() {
        let message = peak_rss_verdict(250, 100, 2.0, "Linux arm64 1.7..1.9x").unwrap_err();
        for part in [
            "peak RSS 250 B is 2.500x the held steady state 100 B",
            "above the 2.0x bound",
            std::env::consts::OS,
            std::env::consts::ARCH,
            "Calibration: Linux arm64 1.7..1.9x.",
            "rerun once",
            "Do not widen the bound",
        ] {
            assert!(message.contains(part), "{part:?} missing from {message}");
        }
    }

    #[test]
    fn a_gate_that_held_nothing_fails_rather_than_dividing_by_zero() {
        let message = peak_rss_verdict(10, 0, 2.0, "x").unwrap_err();
        assert!(message.contains("held 0 bytes"), "{message}");
    }
}
