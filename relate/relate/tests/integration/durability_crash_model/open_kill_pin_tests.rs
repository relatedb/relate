//! Unit tests for `decide_open` (exact WAL segment count and listing),
//! `decide_open_outcome` (best-effort cleanup), and the retired REL8-4382
//! uncertain-outcome refusal regression test.

use std::sync::Arc;

use relate_storage::{atomic_write, MemoryVfs, Vfs};
use relate_test_support::crash_vfs::{CrashState, CrashVfs, RefusedCall};

use super::open_kill_pins::{decide_open, decide_open_outcome, OpenOutcome};
use super::{Mode, Step};

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| name.to_string()).collect()
}

#[test]
fn a_wal_layout_or_litter_difference_is_rejected() {
    let clean = names(&["00000001.log", "00000002.log"]);
    let with = |extra: &[&str]| {
        let mut all = clean.clone();
        all.extend(names(extra));
        all.sort();
        all
    };
    assert_eq!(decide_open(&clean, &clean), Ok(()));
    // Segment count shortfall or surplus.
    assert!(decide_open(&names(&["00000001.log"]), &clean).is_err());
    assert!(decide_open(&[], &clean).is_err());
    assert!(decide_open(
        &names(&["00000001.log", "00000002.log", "00000003.log"]),
        &clean
    )
    .is_err());
    // Same segment count, different segment name.
    assert!(decide_open(&names(&["00000001.log", "00000003.log"]), &clean).is_err());
    // Temporary-file litter or any other stray file.
    assert!(decide_open(&with(&["00000001.log.tmp-ab12"]), &clean).is_err());
    assert!(decide_open(&with(&["00000002.log.tmp-"]), &clean).is_err());
    assert!(decide_open(&with(&["junk.bin"]), &clean).is_err());
    assert!(decide_open(&with(&["00000001.log.bak"]), &clean).is_err());
}

/// The chain of three killed commits that previously triggered the REL8-4382
/// `uncertain WAL outcome` refusal.
const REFUSAL_STEPS: [Step; 4] = [
    Step::Commit,
    Step::KillInCommit { after: 1 },
    Step::KillInCommit { after: 3 },
    Step::KillInCommit { after: 1 },
];

/// The retired uncertain-outcome refusal (REL8-4382): none of `Mode::ALL`
/// refuse the `REFUSAL_STEPS` chain with `uncertain WAL outcome`.
#[test]
fn the_retired_uncertain_outcome_refusal_chain_runs_clean() {
    for mode in Mode::ALL {
        if let Err(violation) = super::run_deep(mode, &REFUSAL_STEPS) {
            panic!(
                "{mode:?} {}: {}",
                super::literal(&REFUSAL_STEPS),
                violation.detail
            );
        }
    }
}

/// The killed call of a removal of `path`.
pub(super) fn removal(path: &str) -> RefusedCall {
    RefusedCall::Remove {
        paths: vec![path.to_string()],
    }
}

#[test]
fn an_open_over_a_dead_process_is_only_a_swallowed_temporary_cleanup() {
    use OpenOutcome::{Consistent, SwallowedCleanup};
    let call = |path| Some(removal(path));
    assert_eq!(decide_open_outcome(true, false, None), Ok(Consistent));
    assert_eq!(decide_open_outcome(false, true, None), Ok(Consistent));
    assert_eq!(
        decide_open_outcome(
            true,
            true,
            call(".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef").as_ref()
        ),
        Ok(SwallowedCleanup)
    );
    assert_eq!(
        decide_open_outcome(
            true,
            true,
            call("nodes/0-262144-0123456789abcdef0123456789abcdef.parquet").as_ref()
        ),
        Ok(SwallowedCleanup)
    );
    // No swallowed removal was seen under these, so none is permitted.
    for path in [
        "relationships/0-262144-0123456789abcdef0123456789abcdef.parquet",
        "ontology/0-262144-0123456789abcdef0123456789abcdef.parquet",
        "nodes/manifest.json",
        "wal/00000001.log.parquet",
        "wal/00000002.log",
    ] {
        assert!(
            decide_open_outcome(true, true, call(path).as_ref()).is_err(),
            "{path}"
        );
    }
    // Success over a dead process after any other killed call, or none, or a
    // removal that is not wholly best-effort cleanup, is a finding.
    assert!(decide_open_outcome(true, true, None).is_err());
    let rename = RefusedCall::Rename {
        from: ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef".into(),
        to: ".relate/schema/schema.cypher".into(),
    };
    assert!(decide_open_outcome(true, true, Some(&rename)).is_err());
    let write = RefusedCall::Write {
        path: ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef".into(),
    };
    assert!(decide_open_outcome(true, true, Some(&write)).is_err());
    let mixed = RefusedCall::Remove {
        paths: vec![
            "nodes/0-262144-0123456789abcdef0123456789abcdef.parquet".into(),
            "relationships/0-262144-0123456789abcdef0123456789abcdef.parquet".into(),
        ],
    };
    assert!(decide_open_outcome(true, true, Some(&mixed)).is_err());
    assert!(decide_open_outcome(true, true, Some(&RefusedCall::Remove { paths: vec![] })).is_err());
    // An open failing without a kill is a finding.
    assert!(decide_open_outcome(false, false, None).is_err());
}

/// The permitted names are anchored to the engine's own grammar: a
/// temporary is `<stem>.tmp-<32 lowercase hex>` as the FINAL component
/// (outside the WAL, whose temporaries are a pinned defect with its own
/// decision), a node part is `nodes/<lo>-<hi>[-<32 hex>].parquet` directly in
/// that directory. Anything that merely contains the pieces is a finding.
#[test]
fn the_permitted_removal_names_are_anchored_to_the_engine_grammar() {
    const HEX: &str = "0123456789abcdef0123456789abcdef";
    let swallowed = |path: &str| decide_open_outcome(true, true, Some(&removal(path)));
    let ok = OpenOutcome::SwallowedCleanup;
    // The shapes the engine writes (a temporary beside its destination; a
    // node part with a generation, and the legacy fixed spelling).
    assert_eq!(swallowed(&format!("schema.cypher.tmp-{HEX}")), Ok(ok));
    assert_eq!(
        swallowed(&format!(".relate/schema/schema.cypher.tmp-{HEX}")),
        Ok(ok)
    );
    assert_eq!(swallowed(&format!("nodes/0-262144-{HEX}.parquet")), Ok(ok));
    assert_eq!(swallowed("nodes/0-262144.parquet"), Ok(ok));
    for (what, path) in [
        (
            "`.tmp-` in a directory component",
            format!("a.tmp-{HEX}/schema.cypher"),
        ),
        (
            "`.tmp-` mid-name with a suffix after the token",
            format!("schema.cypher.tmp-{HEX}.bak"),
        ),
        ("a short token", "schema.cypher.tmp-ab12".to_string()),
        (
            "an upper-case token",
            format!("schema.cypher.tmp-{}", HEX.to_uppercase()),
        ),
        (
            "a 31-character token",
            format!("schema.cypher.tmp-{}", &HEX[1..]),
        ),
        ("an empty stem", format!(".tmp-{HEX}")),
        (
            "a WAL segment temporary",
            format!("wal/00000001.log.tmp-{HEX}"),
        ),
        ("a WAL segment name", "wal/00000001.log".to_string()),
        ("a nested part", format!("nodes/x/0-262144-{HEX}.parquet")),
        (
            "a part in another directory",
            format!("data/nodes/0-262144-{HEX}.parquet"),
        ),
        (
            "a part with a short generation",
            "nodes/0-262144-ab12.parquet".to_string(),
        ),
        (
            "a part with a leading-zero id",
            format!("nodes/00-262144-{HEX}.parquet"),
        ),
        ("a part with hi <= lo", format!("nodes/5-5-{HEX}.parquet")),
        (
            "a part with a non-numeric id",
            format!("nodes/a-262144-{HEX}.parquet"),
        ),
        (
            "a part with an extra field",
            format!("nodes/0-262144-{HEX}-x.parquet"),
        ),
        (
            "a part without the extension",
            format!("nodes/0-262144-{HEX}"),
        ),
    ] {
        assert!(swallowed(&path).is_err(), "{what}: {path}");
    }
}

/// A removal the kill hit, with `before` served just ahead of it: what the
/// permission judges is the killed call, never the served neighbour.
fn killed_after(
    before: impl FnOnce(&CrashVfs),
    killed: impl FnOnce(&CrashVfs),
) -> Option<RefusedCall> {
    let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    for path in [
        "nodes/0-262144-0123456789abcdef0123456789abcdef.parquet",
        "relationships/0-262144-cd34.parquet",
        ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef",
        "stray",
    ] {
        atomic_write(&*vfs, path, b"x").expect("the disk is seeded");
    }
    vfs.arm_crash_after(1);
    before(&vfs);
    killed(&vfs);
    assert_eq!(vfs.state(), CrashState::Dead, "the kill fired");
    vfs.refused_call()
}

#[test]
fn a_kill_on_a_forbidden_removal_right_after_a_permitted_one_is_a_finding() {
    let killed = killed_after(
        |vfs| {
            vfs.remove_file("nodes/0-262144-0123456789abcdef0123456789abcdef.parquet")
                .unwrap()
        },
        |vfs| {
            assert!(vfs
                .remove_file("relationships/0-262144-cd34.parquet")
                .is_err())
        },
    );
    // The permitted removal was the last call served; the call the kill hit
    // was the forbidden one, and it is the one judged.
    assert_eq!(killed, Some(removal("relationships/0-262144-cd34.parquet")));
    assert!(decide_open_outcome(true, true, killed.as_ref()).is_err());
}

#[test]
fn a_kill_on_a_permitted_removal_is_excused_whatever_the_served_neighbour_was() {
    let killed = killed_after(
        |vfs| vfs.rename("stray", "stray2").unwrap(),
        |vfs| {
            assert!(vfs
                .remove_file(".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef")
                .is_err())
        },
    );
    assert_eq!(
        killed,
        Some(removal(
            ".relate/schema/schema.cypher.tmp-0123456789abcdef0123456789abcdef"
        ))
    );
    assert_eq!(
        decide_open_outcome(true, true, killed.as_ref()),
        Ok(OpenOutcome::SwallowedCleanup)
    );
}
