//! The LOAD CSV flag family (ADR-0081, ADR-0723): `--load-csv-dir`,
//! `--load-csv-max-bytes`, `--load-csv-remote` — one sub-parser beside the
//! parse loop's other extracted families (`env`, `snapshot_format`), so
//! `flags.rs` stays under the repo's 1k-line file budget while the family
//! grows.

use crate::help::HelpScope;

use super::{parse_authored_value, take_value, Flags};

/// Apply one LOAD CSV flag into `state`, or report that `arg` is not a
/// family flag. Called by the session-flag walk *before* its general
/// match, so this module owns the family's membership outright — the
/// three names are spelled once, here. Returns `true` when `arg` was a
/// family flag (a value-taking member may consume argv through
/// [`take_value`]); anything else returns `false` **without consuming any
/// argv**, so the caller's match proceeds untouched. `scope` selects the
/// synopsis for a missing value.
pub(super) fn apply(
    arg: &str,
    args: &[String],
    i: &mut usize,
    state: &mut Flags,
    scope: HelpScope,
) -> bool {
    match arg {
        "--load-csv-dir" => {
            state.load_csv_dir = Some(std::path::PathBuf::from(take_value(
                args, i, arg, scope, "a path",
            )));
            true
        }
        "--load-csv-max-bytes" => {
            // ADR-0081: the per-file cap, the SIZE grammar of the other
            // memory knobs; the 1..=64 MiB range is the engine's one
            // enforcer (one composite with the grammar), consulted here so
            // a bad value dies as a usage error (exit 2) before any store
            // opens — and again at the open for a value the environment
            // supplied.
            let value = take_value(args, i, arg, scope, "a SIZE (bytes or mb/mib/gb/gib)");
            let n = parse_authored_value(|| relate::parse_load_csv_max_bytes(arg, value));
            state.load_csv_max_bytes = Some(n);
            true
        }
        // Every build parses it (ADR-0270): only the fetch is feature-gated.
        "--load-csv-remote" => {
            state.load_csv_remote = true;
            true
        }
        _ => false,
    }
}
