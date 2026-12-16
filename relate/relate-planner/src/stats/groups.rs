//! Output-size estimates of the grouping operators: how many rows an
//! aggregation, a `DISTINCT` or a top-k window hands on. The one home of
//! the formulas — a consumer (EXPLAIN's operator estimate today) calls
//! these and keeps no second copy.
//!
//! Both curves are the classical uniform-draw forms (PostgreSQL's
//! `estimate_num_groups`, `selfuncs.c`): `N` rows landing in `P` equally
//! likely groups occupy `P * (1 - e^(-N/P))` of them, and `p` of `N` rows
//! passing a filter leave a key of `d` distinct values
//! `d * (1 - ((N - p) / N)^(N / d))` of its values. Neither is a
//! measurement; a caller carries the weaker provenance of its inputs.

/// The distinct groups `rows` draws occupy among `groups` equally likely
/// ones: `P * (1 - e^(-N/P))`. Zero when either side is zero.
fn occupancy(rows: f64, groups: f64) -> f64 {
    if rows <= 0.0 || groups <= 0.0 {
        return 0.0;
    }
    groups * (1.0 - (-rows / groups).exp())
}

/// The rows a grouped output holds: `input_rows` landing in the product of
/// the keys' distinct counts, clamped to `1..=input_rows` (a group needs a
/// row; a non-empty input has a group). No key — a global aggregate — is
/// one row whatever the input.
pub fn group_count(input_rows: u64, key_distinct: &[u64]) -> u64 {
    if key_distinct.is_empty() {
        return 1;
    }
    if input_rows == 0 {
        return 0;
    }
    let domain = key_distinct
        .iter()
        .fold(1.0_f64, |product, d| product * (*d).max(1) as f64);
    let groups = occupancy(input_rows as f64, domain).round() as u64;
    groups.clamp(1, input_rows)
}

/// The distinct values of a key that survive a filter: a key of `distinct`
/// values over `total` rows, of which `passing` pass, keeps
/// `d * (1 - ((N - p) / N)^(N / d))`, clamped to `0..=min(distinct,
/// passing)` and at least one when any row passes.
pub fn distinct_after_filter(distinct: u64, total: u64, passing: u64) -> u64 {
    if distinct == 0 || total == 0 || passing == 0 {
        return 0;
    }
    if passing >= total {
        return distinct;
    }
    let (d, n, p) = (distinct as f64, total as f64, passing as f64);
    let kept = d * (1.0 - ((n - p) / n).powf(n / d));
    (kept.round() as u64).clamp(1, distinct.min(passing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_global_aggregate_is_one_row() {
        assert_eq!(group_count(0, &[]), 1);
        assert_eq!(group_count(1_000_000, &[]), 1);
    }

    #[test]
    fn an_empty_input_has_no_groups() {
        assert_eq!(group_count(0, &[10]), 0);
    }

    /// 100 draws into 100 groups: 100 * (1 - e^-1) = 63.2.
    #[test]
    fn occupancy_of_as_many_rows_as_groups() {
        assert_eq!(group_count(100, &[100]), 63);
    }

    /// 1000 draws into 10 groups: 10 * (1 - e^-100) is all ten.
    #[test]
    fn many_rows_fill_few_groups() {
        assert_eq!(group_count(1000, &[10]), 10);
    }

    /// Two keys multiply: 10 * 20 = 200 cells; 200 draws occupy
    /// 200 * (1 - e^-1) = 126.4.
    #[test]
    fn keys_multiply_before_the_occupancy_curve() {
        assert_eq!(group_count(200, &[10, 20]), 126);
    }

    #[test]
    fn groups_never_exceed_the_input() {
        assert_eq!(group_count(5, &[1_000_000]), 5);
        assert_eq!(group_count(1, &[3]), 1);
    }

    #[test]
    fn a_zero_distinct_count_is_read_as_one() {
        assert_eq!(group_count(10, &[0]), 1);
    }

    /// Half of 1000 rows over 100 values: 100 * (1 - 0.5^10) = 99.9.
    #[test]
    fn half_the_rows_keep_nearly_every_value() {
        assert_eq!(distinct_after_filter(100, 1000, 500), 100);
    }

    /// 10 of 1000 rows over 100 values: 100 * (1 - 0.99^10) = 9.56.
    #[test]
    fn a_selective_filter_keeps_about_its_rows() {
        assert_eq!(distinct_after_filter(100, 1000, 10), 10);
    }

    /// A unique key (d = N): the survivors are the passing rows.
    #[test]
    fn a_unique_key_keeps_one_value_per_passing_row() {
        assert_eq!(distinct_after_filter(1000, 1000, 250), 250);
    }

    #[test]
    fn the_edges_of_the_filter() {
        assert_eq!(distinct_after_filter(100, 1000, 0), 0);
        assert_eq!(distinct_after_filter(100, 1000, 1000), 100);
        assert_eq!(distinct_after_filter(100, 1000, 5000), 100);
        assert_eq!(distinct_after_filter(0, 1000, 10), 0);
        assert_eq!(distinct_after_filter(100, 0, 10), 0);
    }
}
