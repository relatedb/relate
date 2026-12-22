//! Negative controls of the sampled tier's listing: every finding the entries
//! of `SAMPLED_FAILURES` admit is admitted on all of its conditions, so a
//! crafted finding that differs from an admitted one in exactly one of them is
//! unlisted. A predicate that stops checking a condition (accepts any finding
//! of a codec, ignores the text, the persistence class, the epoch or the root)
//! turns one of these red. The run-path controls inject such a finding into a
//! real sampled run, through the very function the proptest judges with. Also
//! the tier-level regressions of the stop attribution.

use std::collections::BTreeSet;

use super::canaries::checkpoint_calls;
use super::*;
use crate::oracle::Kind;
use crate::sampled_defects::{Loss, Root, Text};
use proptest::test_runner::Config;

/// An admitted finding of one entry and the context it is judged in, with every
/// condition of the signature at its first alternative.
struct Case {
    entry: &'static SampledFailure,
    codec: SnapshotCodecKind,
    located: Located,
    steps: Vec<Step>,
    fired: Vec<usize>,
    roots: Option<Vec<&'static str>>,
    fresh: Vec<bool>,
    states: Option<(Json, Json)>,
}

struct Fixed(Option<(Json, Json)>);

impl StateSource for Fixed {
    fn of(&self, _: &Located) -> Option<(Json, Json)> {
        self.0.clone()
    }
}

/// A node list state: `ids` nodes, nothing else.
fn graph(ids: &[u64]) -> Json {
    serde_json::json!({
        "nodes": ids.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>(),
        "rels": [],
        "commit_ts": 7,
    })
}

const HASH: &str = "0123456789abcdef0123456789abcdef";

/// The finding text and, for a state mismatch, the states a `text` is shown by.
fn shown_by(text: Text) -> (String, Option<(Json, Json)>) {
    match text {
        Text::NodesLost => (
            "recovered state is not prefix 2: got {} want {}".into(),
            Some((graph(&[]), graph(&[1, 2]))),
        ),
        Text::SomeNodesLost => (
            "recovered state is not prefix 2: got {} want {}".into(),
            Some((graph(&[1]), graph(&[1, 2]))),
        ),
        Text::ChangedOnDisk => (
            "the markdown vault changed on disk while uncheckpointed writes were pending (deleted: a.md)".into(),
            None,
        ),
        Text::MissingNodesPart => (
            format!("open failed: storage error: missing nodes/5-100-{HASH}.parquet"),
            None,
        ),
        Text::MissingRelationshipsPart => (
            format!("open failed: storage error: missing relationships/5-100-{HASH}.parquet"),
            None,
        ),
        Text::ManifestMissing => (
            "manifest.json is missing but snapshot object nodes/x exists".into(),
            None,
        ),
    }
}

fn finding(entry: &SampledFailure, detail: String, persistence: Persistence) -> Located {
    Located {
        steps: Vec::new(),
        finding: crate::oracle::Finding {
            kinds: entry.kinds.iter().copied().collect::<BTreeSet<_>>(),
            detail,
            policy: CUT_POLICY,
            persistence,
            at: 3,
            inner: None,
        },
    }
}

fn dir_order() -> Persistence {
    Persistence::DirOrder { keep: vec![1] }
}

fn baseline(entry: &'static SampledFailure) -> Case {
    let (detail, states) = shown_by(entry.texts[0].value);
    let (steps, fired, roots, fresh) = match entry.root {
        Root::Kill => (
            vec![Step::AppendA, Step::Checkpoint, Step::Restart, Step::Sync],
            vec![1],
            Some(vec![entry.ticket]),
            vec![false],
        ),
        Root::FreshStore(_) => (
            vec![Step::Checkpoint, Step::Restart, Step::Checkpoint],
            vec![0],
            Some(Vec::new()),
            vec![true],
        ),
    };
    Case {
        entry,
        codec: entry.codec,
        located: finding(entry, detail, Persistence::PowerLoss),
        steps,
        fired,
        roots,
        fresh,
        states,
    }
}

impl Case {
    fn judged(&self, f: impl FnOnce(&Judged<'_>, &Located) -> bool) -> bool {
        let states = Fixed(self.states.clone());
        let roots = self.roots.as_deref();
        let judged = Judged {
            codec: self.codec,
            steps: &self.steps,
            fired: &self.fired,
            roots,
            fresh: &self.fresh,
            states: &states,
        };
        f(&judged, &self.located)
    }

    /// The entry the finding is listed under, by `listed` (the predicate the
    /// sampled tests call), if any.
    fn listed(&self) -> Option<&'static SampledFailure> {
        let mut found = None;
        self.judged(|judged, located| {
            found = listed(judged, located);
            true
        });
        found
    }

    fn matched(&self) -> bool {
        self.judged(|judged, located| self.entry.matches(judged, located).is_some())
    }
}

fn each_case(check: impl Fn(&Case)) {
    for entry in &SAMPLED_FAILURES {
        check(&baseline(entry));
    }
}

/// The control's own premise: the unperturbed finding is admitted, by the
/// entry it was built for, with every alternative of its first condition.
#[test]
fn the_unperturbed_finding_of_every_entry_is_listed_under_that_entry() {
    for entry in &SAMPLED_FAILURES {
        let case = baseline(entry);
        assert!(
            case.matched(),
            "{}: the baseline is admitted",
            entry.summary
        );
        let found = case
            .listed()
            .unwrap_or_else(|| panic!("{}: listed", entry.summary));
        assert_eq!(found.codec, entry.codec);
        assert_eq!(found.ticket, entry.ticket);
        for alt in entry.losses {
            let mut case = baseline(entry);
            case.located.finding.persistence = match alt.value {
                Loss::PowerLoss => Persistence::PowerLoss,
                Loss::DirOrder => dir_order(),
            };
            assert!(case.matched(), "{:?} is admitted", alt.value);
        }
        for alt in entry.texts {
            let mut case = baseline(entry);
            (case.located.finding.detail, case.states) = shown_by(alt.value);
            assert!(case.matched(), "{:?} is admitted", alt.value);
        }
    }
}

/// No checkpoint kill fired, or the kill was in an earlier epoch: unlisted.
#[test]
fn a_finding_with_no_checkpoint_kill_in_its_epoch_is_unlisted() {
    each_case(|case| {
        let mut none = baseline(case.entry);
        none.fired.clear();
        assert!(none.listed().is_none(), "no kill: {}", case.entry.summary);

        let mut earlier = baseline(case.entry);
        let kill = earlier.fired[0];
        earlier.steps.insert(kill + 2, Step::PowerCut);
        assert!(
            earlier.listed().is_none(),
            "earlier epoch: {}",
            case.entry.summary
        );
    });
}

/// The persistence classes outside a signature (a kill, a tear, a zero fill)
/// are unlisted, whatever else matches.
#[test]
fn a_finding_under_another_persistence_class_is_unlisted() {
    each_case(|case| {
        for other in [
            Persistence::Kill,
            Persistence::Torn { write: 1, at: 1 },
            Persistence::ZeroFill { path: "x".into() },
        ] {
            let mut crafted = baseline(case.entry);
            crafted.located.finding.persistence = other.clone();
            assert!(
                crafted.listed().is_none(),
                "{other:?}: {}",
                case.entry.summary
            );
        }
    });
}

/// Wrong text: another entry's text, text of the right kind of finding with a
/// different shape, and text where the states are no pure loss of nodes.
#[test]
fn a_finding_with_the_wrong_text_is_unlisted() {
    each_case(|case| {
        for text in [
            "unrelated failure".to_string(),
            "open failed: storage error: boom".to_string(),
            "recovered state is not prefix 2: got x want y".to_string(),
        ] {
            let mut crafted = baseline(case.entry);
            crafted.located.finding.detail = text.clone();
            crafted.states = Some((graph(&[1, 2]), graph(&[1, 2])));
            assert!(
                crafted.listed().is_none(),
                "{text:?}: {}",
                case.entry.summary
            );
        }
    });
    // A state mismatch that is not a pure loss of nodes: a node the expected
    // state does not hold, extra nodes, a changed counter.
    let vault = &SAMPLED_FAILURES[0];
    for states in [
        (graph(&[1, 9]), graph(&[1, 2])),
        (graph(&[1, 2, 3]), graph(&[1, 2])),
        (graph(&[1, 2]), graph(&[1, 2])),
        (
            serde_json::json!({"nodes": [], "rels": [], "commit_ts": 8}),
            graph(&[1, 2]),
        ),
    ] {
        let mut crafted = baseline(vault);
        crafted.states = Some(states.clone());
        assert!(crafted.listed().is_none(), "{states:?}");
    }
    let mut crafted = baseline(vault);
    crafted.states = None;
    assert!(crafted.listed().is_none(), "no rebuilt states");
}

/// A text that is another entry's, under this entry's kinds.
#[test]
fn another_entrys_text_is_unlisted_under_these_kinds() {
    for entry in &SAMPLED_FAILURES {
        for other in &SAMPLED_FAILURES {
            for alt in other.texts {
                if entry.texts.iter().any(|own| own.value == alt.value) {
                    continue;
                }
                let mut crafted = baseline(entry);
                (crafted.located.finding.detail, crafted.states) = shown_by(alt.value);
                assert!(
                    crafted.listed().is_none(),
                    "{:?} under {}",
                    alt.value,
                    entry.summary
                );
            }
        }
    }
}

/// The Parquet part-path shapes: right prefix and directory only, the whole
/// text, `<lsn>-<bytes>-<32 hex digits>`; each text names its own directory.
#[test]
fn a_wrong_parquet_part_path_is_unlisted() {
    let open = "open failed: storage error: missing ";
    let wrong = |dir: &str| {
        vec![
            format!("{open}{dir}/5-100-{HASH}.json"),
            format!("{open}{dir}/5-100-{}.parquet", &HASH[..31]),
            format!("{open}{dir}/5-100-{HASH}0.parquet"),
            format!("{open}{dir}/5-{HASH}.parquet"),
            format!("{open}{dir}/5-100-{HASH}-1.parquet"),
            format!("{open}{dir}/x-100-{HASH}.parquet"),
            format!("{open}{dir}/5-100-{}.parquet", "g".repeat(32)),
            format!("{open}{dir}/sub/5-100-{HASH}.parquet"),
            format!("open failed: storage error: gone {dir}/5-100-{HASH}.parquet"),
            format!("{open}{dir}/5-100-{HASH}.parquet and more"),
            format!("{dir}/5-100-{HASH}.parquet"),
        ]
    };
    for (text, dir, other) in [
        (Text::MissingNodesPart, "nodes", "relationships"),
        (Text::MissingRelationshipsPart, "relationships", "nodes"),
    ] {
        let own = format!("{open}{dir}/5-100-{HASH}.parquet");
        assert!(text.shown_by(&own, None), "{own}");
        let foreign = format!("{open}{other}/5-100-{HASH}.parquet");
        assert!(!text.shown_by(&foreign, None), "{foreign}");
        for detail in wrong(dir) {
            assert!(!text.shown_by(&detail, None), "{text:?}: {detail}");
        }
    }
    // Through the predicate: the entry that names both parts refuses a path
    // that is neither.
    let both = SAMPLED_FAILURES
        .iter()
        .find(|entry| {
            entry
                .texts
                .iter()
                .any(|alt| alt.value == Text::MissingNodesPart)
        })
        .expect("an entry names a missing part");
    for detail in wrong("nodes").into_iter().chain(wrong("relationships")) {
        let mut crafted = baseline(both);
        crafted.located.finding.detail = detail.clone();
        assert!(crafted.listed().is_none(), "{detail}");
    }
}

/// Wrong codec and wrong kinds: a finding of the other codec, of another kind
/// or of more kinds than the entry names.
#[test]
fn a_finding_of_another_codec_or_kind_is_unlisted() {
    each_case(|case| {
        for codec in [SnapshotCodecKind::Markdown, SnapshotCodecKind::Parquet] {
            if codec == case.entry.codec {
                continue;
            }
            let mut crafted = baseline(case.entry);
            crafted.codec = codec;
            assert!(
                crafted.listed().is_none(),
                "{codec:?}: {}",
                case.entry.summary
            );
        }
        for kinds in [
            vec![Kind::StateMismatch, Kind::OpenFailed],
            vec![Kind::SuffixHole],
            vec![Kind::BarrieredCommitLost],
            vec![],
        ] {
            let mut crafted = baseline(case.entry);
            crafted.located.finding.kinds = kinds.iter().copied().collect();
            assert!(
                crafted.listed().is_none(),
                "{kinds:?}: {}",
                case.entry.summary
            );
        }
        let mut with_more = baseline(case.entry);
        with_more.located.finding.kinds.insert(Kind::SuffixHole);
        assert!(
            with_more.listed().is_none(),
            "an extra kind: {}",
            case.entry.summary
        );
    });
}

/// Root binding: a kill-rooted entry needs a killed checkpoint of its own
/// ticket in the epoch; a fresh-store entry needs the first publication killed
/// and a later checkpoint.
#[test]
fn a_finding_without_its_root_is_unlisted() {
    each_case(|case| match case.entry.root {
        Root::Kill => {
            let mut no_root = baseline(case.entry);
            no_root.roots = Some(Vec::new());
            assert!(
                no_root.listed().is_none(),
                "no root: {}",
                case.entry.summary
            );
            let mut other = baseline(case.entry);
            other.roots = Some(vec!["REL8-0"]);
            assert!(
                other.listed().is_none(),
                "another ticket's root: {}",
                case.entry.summary
            );
            let mut none = baseline(case.entry);
            none.roots = None;
            assert!(
                none.listed().is_none(),
                "the kill's own judging has nothing after it: {}",
                case.entry.summary
            );
        }
        Root::FreshStore(_) => {
            let mut not_fresh = baseline(case.entry);
            not_fresh.fresh = vec![false];
            assert!(not_fresh.listed().is_none(), "not the first publication");
            let mut no_checkpoint = baseline(case.entry);
            no_checkpoint.steps = vec![Step::Checkpoint, Step::Restart];
            assert!(no_checkpoint.listed().is_none(), "an empty `after`");
            no_checkpoint.steps = vec![Step::Checkpoint, Step::Restart, Step::AppendA, Step::Sync];
            assert!(no_checkpoint.listed().is_none(), "no later checkpoint");
            let mut kill_only = baseline(case.entry);
            kill_only.roots = None;
            kill_only.steps = vec![Step::Checkpoint, Step::Restart];
            assert!(kill_only.listed().is_none(), "the kill's own judging");
            // The first publication's kill followed by a further killed
            // checkpoint (the later checkpoint, itself killed) is the
            // `Earlier` position: listed with it, unlisted when the fresh
            // kill is the later one (nothing follows it) or the entry does
            // not name the position.
            let mut earlier = baseline(case.entry);
            earlier.steps = vec![
                Step::Checkpoint,
                Step::Restart,
                Step::Checkpoint,
                Step::Restart,
            ];
            earlier.fired = vec![0, 2];
            earlier.fresh = vec![true, false];
            assert!(earlier.listed().is_some(), "the earlier fresh kill");
            earlier.fresh = vec![false, true];
            assert!(
                earlier.listed().is_none(),
                "the fresh kill has nothing after it"
            );
            earlier.fresh = vec![false, false];
            assert!(earlier.listed().is_none(), "no fresh kill");
        }
    });
}

/// `later` lists every step a sampled epoch can hold, each with its witness
/// (a power cut ends the epoch). A step
/// added to the sampled alphabet fails here until every entry has a witness for
/// it, instead of being admitted by a list that never constrained it.
#[test]
fn later_names_every_step_a_sampled_epoch_can_hold() {
    let epoch: BTreeSet<String> = CUT_ALPHABET
        .iter()
        .chain(&[Step::Restart])
        .filter(|step| **step != Step::PowerCut)
        .map(|step| format!("{step:?}"))
        .collect();
    for entry in &SAMPLED_FAILURES {
        let named: BTreeSet<String> = entry
            .later
            .iter()
            .map(|alt| format!("{:?}", alt.value))
            .collect();
        assert_eq!(named, epoch, "{}", entry.summary);
    }
}

/// A kill in the rotation before the pin is no killed checkpoint of the epoch;
/// one past the pin is.
#[test]
fn a_checkpoint_killed_before_its_pin_is_not_a_fired_kill() {
    for codec in crate::driver::sampled_codecs() {
        let (total, rotation) = checkpoint_calls(codec, &[Step::AppendA]);
        let bound = CodecFacts::of(codec).sampled_bound();
        let fired = |after: usize| {
            let ops = [
                Op::Plain(Step::AppendA),
                Op::Killed(Step::Checkpoint, after),
            ];
            ran(&ops, codec, &bound, &mut Attributions::default())
                .expect("runs")
                .map(|ran| ran.trail.fired)
        };
        for after in 0..=rotation.min(total - 1) {
            if after < rotation {
                assert_eq!(
                    fired(after),
                    Some(Vec::new()),
                    "{codec:?} {after}: before the pin"
                );
            }
        }
        assert_eq!(
            fired(rotation + 1),
            Some(vec![1]),
            "{codec:?}: past the pin"
        );
    }
}

/// A kill before the pin leaves no listed shape behind it: the epoch's
/// checkpoint kill that `fired` records is the one past the pin, so counting
/// the earlier ones would only widen the root of a defect they never show.
#[test]
fn a_kill_before_the_pin_leaves_no_finding_whatever_follows() {
    let steps = [
        Step::AppendA,
        Step::AppendB,
        Step::Sync,
        Step::Rotate,
        Step::Checkpoint,
        Step::Restart,
    ];
    for codec in crate::driver::sampled_codecs() {
        let (_, rotation) = checkpoint_calls(codec, &[Step::AppendA]);
        let bound = CodecFacts::of(codec).sampled_bound();
        for after in 0..rotation {
            for first in steps {
                for second in steps {
                    let ops = [
                        Op::Plain(Step::AppendA),
                        Op::Killed(Step::Checkpoint, after),
                        Op::Plain(first),
                        Op::Plain(second),
                    ];
                    let Some(ran) =
                        ran(&ops, codec, &bound, &mut Attributions::default()).expect("runs")
                    else {
                        continue;
                    };
                    assert!(
                        ran.findings.is_empty(),
                        "{codec:?} {ops:?}: {:?}",
                        ran.findings
                            .iter()
                            .map(|l| &l.finding.detail)
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}

/// A power cut after a vault checkpoint kill whose image still carries the
/// kill's lost roll-forward stops the run (the cut recovers elsewhere); the
/// stop is attributed to the listed entry whose finding the cut image shows,
/// and counted under its ticket.
#[test]
fn a_cut_after_a_listed_kill_is_attributed_and_counted() {
    let ops = [
        Op::Killed(Step::AppendA, 3),
        Op::Plain(Step::AppendB),
        Op::Killed(Step::Checkpoint, 36),
        Op::Plain(Step::PowerCut),
    ];
    let codec = SnapshotCodecKind::Markdown;
    let mut tally = Attributions::default();
    let bound = CodecFacts::of(codec).sampled_bound();
    assert!(ran(&ops, codec, &bound, &mut tally)
        .expect("the stop is attributed")
        .is_none());
    assert_eq!(tally.count("REL8-4189"), 1, "{}", tally.report());
}

/// A power cut that stops a run with no checkpoint kill in its epoch is no
/// attribution, whatever a kill of an earlier epoch left.
#[test]
fn a_kill_before_an_earlier_power_cut_is_not_the_cuts_epoch() {
    let steps = [
        Step::Checkpoint,
        Step::Restart,
        Step::PowerCut,
        Step::AppendA,
    ];
    assert_eq!(after_the_kill(&steps, &[0]), None);
    assert_eq!(after_the_kill(&steps[..2], &[0]), Some(&[][..]));
    assert_eq!(after_the_kill(&steps[3..], &[]), None);
}

/// A finding no entry names: another kind, an unrelated text, an image of no
/// listed persistence class.
fn crafted() -> Located {
    Located {
        steps: Vec::new(),
        finding: crate::oracle::Finding {
            kinds: BTreeSet::from([Kind::CrashInsideOpen]),
            detail: "a crafted finding no entry names".into(),
            persistence: Persistence::Kill,
            at: 0,
            policy: CUT_POLICY,
            inner: None,
        },
    }
}

/// The real findings of the last step of `ops` on `codec`.
fn real_findings(ops: &[Op], codec: SnapshotCodecKind) -> Vec<Located> {
    let bound = CodecFacts::of(codec).sampled_bound();
    ran(ops, codec, &bound, &mut Attributions::default())
        .expect("runs")
        .expect("not stopped")
        .findings
}

/// The run-path control. A crafted out-of-signature finding is injected into a
/// real sampled run, judged by `judge`, the one function the sampled proptest
/// judges every run with: the run must be red, with the remediation. A
/// judge that maps any finding to a listed entry (or accepts every finding)
/// turns this red, not only the unit controls on `listed`.
#[test]
fn a_crafted_finding_injected_into_a_real_sampled_run_is_red() {
    let runs = [
        vec![Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)],
        vec![
            Op::Killed(Step::AppendA, 3),
            Op::Killed(Step::Checkpoint, 8),
        ],
        vec![
            Op::Plain(Step::AppendB),
            Op::Plain(Step::Sync),
            Op::Killed(Step::Checkpoint, 30),
            Op::Plain(Step::AppendA),
        ],
    ];
    for codec in crate::driver::sampled_codecs() {
        for ops in &runs {
            let mut tally = Attributions::default();
            let outcome = judge(ops, codec, &mut tally, Some(crafted()));
            let error = outcome.expect_err(&format!(
                "{codec:?} {ops:?}: a crafted finding in a real run is red"
            ));
            assert!(
                error.contains("a crafted finding no entry names"),
                "{error}"
            );
            assert!(error.contains("How to fix:"), "{error}");
        }
    }
}

/// The same path under the proptest's own runner and configuration: a run
/// whose every case carries the crafted finding fails the property.
#[test]
fn the_proptest_run_with_a_crafted_finding_is_red() {
    let mut runner = TestRunner::new(Config {
        cases: 16,
        ..config()
    });
    let result = runner.run(&prop::collection::vec(op(), 1..=10), |ops| {
        for codec in crate::driver::sampled_codecs() {
            judge(&ops, codec, &mut Attributions::default(), Some(crafted()))
                .map_err(TestCaseError::fail)?;
        }
        Ok(())
    });
    assert!(result.is_err(), "the crafted finding went unjudged");
}

/// The accepted entries are the only accepted ones, over real runs: each
/// entry's own witness is accepted by `judge`, and the same run is red once a
/// finding is injected that differs from the entry's real finding in one
/// field (kinds, text, persistence class) or is no entry's at all.
#[test]
fn over_a_real_run_only_the_listed_entries_are_accepted() {
    for entry in &SAMPLED_FAILURES {
        // A codec this build does not compile has no witness to replay (the
        // exhaustive tiers filter the same way, `driver::codecs`).
        if !entry.codec.is_compiled() {
            continue;
        }
        let witness = entry.losses[0].witness;
        let real = real_findings(witness, entry.codec);
        assert!(
            !real.is_empty(),
            "{}: the witness shows a finding",
            entry.summary
        );
        judge(witness, entry.codec, &mut Attributions::default(), None).unwrap_or_else(|why| {
            panic!("{}: the listed finding is accepted: {why}", entry.summary)
        });
        let template = real[0].clone();
        let mut near_misses = vec![crafted()];
        let mut text = template.clone();
        text.finding.detail = "open failed: storage error: boom".into();
        near_misses.push(text);
        let mut kinds = template.clone();
        kinds.finding.kinds = BTreeSet::from([Kind::SuffixHole]);
        near_misses.push(kinds);
        let mut more = template.clone();
        more.finding.kinds.insert(Kind::SuffixHole);
        near_misses.push(more);
        let mut loss = template.clone();
        loss.finding.persistence = Persistence::Kill;
        near_misses.push(loss);
        for near in near_misses {
            assert!(
                judge(
                    witness,
                    entry.codec,
                    &mut Attributions::default(),
                    Some(near.clone())
                )
                .is_err(),
                "{}: an injected {:?} is accepted",
                entry.summary,
                near.finding
            );
        }
    }
}

/// A cut stop is attributed only on its own evidence: no checkpoint kill in
/// the epoch is an error, and so is a killed checkpoint whose image shows no
/// listed finding (a vault kill budget that recovers cleanly).
#[test]
fn a_cut_stop_without_a_listed_cut_image_is_not_attributed() {
    let codec = SnapshotCodecKind::Markdown;
    let bound = CodecFacts::of(codec).sampled_bound();
    let scope = Scope {
        codec,
        sweep: Sweep {
            disk: Disk::Memory,
            bound: &bound,
            depth: Depth::Recovery,
        },
    };
    let (total, _) = checkpoint_calls(codec, &[Step::AppendA]);
    let mut clean_kills = 0;
    for after in 0..total {
        let ops = [
            Op::Plain(Step::AppendA),
            Op::Killed(Step::Checkpoint, after),
        ];
        let ran = ran(&ops, codec, &bound, &mut Attributions::default())
            .expect("runs")
            .expect("not stopped");
        let window = TraceWindow::new(&ran.run);
        let no_kill = Trail {
            steps: ran.trail.steps.clone(),
            fired: Vec::new(),
            fired_ops: Vec::new(),
            fired_on_fresh_store: Vec::new(),
        };
        assert!(
            attributed(&ops, &ran.run, &no_kill, &window, &scope).is_err(),
            "{after}: no kill in the epoch"
        );
        if !ran.trail.fired.is_empty() && ran.findings.is_empty() {
            clean_kills += 1;
            assert!(
                attributed(&ops, &ran.run, &ran.trail, &window, &scope).is_err(),
                "{after}: a clean kill's image shows no listed finding"
            );
        }
    }
    assert!(clean_kills > 0, "some vault kill budget recovers cleanly");
}

/// Whether any of `findings` reports a barriered commit lost.
fn reports_barrier_loss(findings: &[Located]) -> bool {
    findings
        .iter()
        .any(|located| located.finding.kinds.contains(&Kind::BarrieredCommitLost))
}

/// A `sync` killed after its segment barriers, before the directory sync that
/// persists the last segment's entry, returned nothing to its caller: the
/// oracle claims no commit covered by those barriers. (Other findings of the
/// kill may remain; only the barrier claim is pinned here.)
#[test]
fn a_sync_killed_before_its_directory_sync_acknowledges_nothing() {
    let ops = [
        Op::Plain(Step::AppendA),
        Op::Plain(Step::RotateRelaxed),
        Op::Plain(Step::AppendA),
        Op::Killed(Step::RotateRelaxed, 2),
        Op::Killed(Step::Sync, 2),
    ];
    for codec in crate::driver::sampled_codecs() {
        assert!(
            !reports_barrier_loss(&real_findings(&ops, codec)),
            "{codec:?}: a barrier inside an unfinished sync covered a commit"
        );
    }
}

/// The same shape without a kill judges clean: the sync returned, and every
/// barrier it issued is an acknowledgement the image honours.
#[test]
fn a_completed_rotate_relaxed_sync_run_judges_clean() {
    let ops = [
        Op::Plain(Step::AppendA),
        Op::Plain(Step::RotateRelaxed),
        Op::Plain(Step::AppendA),
        Op::Plain(Step::RotateRelaxed),
        Op::Plain(Step::Sync),
    ];
    for codec in crate::driver::sampled_codecs() {
        let findings = real_findings(&ops, codec);
        assert!(
            findings.is_empty(),
            "{codec:?}: {:?}",
            findings.first().map(|f| &f.finding.detail)
        );
    }
}

/// A barrier of a call that returned still counts, and the acknowledgement of
/// the sync's return is what carries it: the same trace and model cover the
/// commit once the sync's return is recorded, and cover nothing before it.
#[test]
fn a_returned_syncs_barrier_still_covers_its_commit() {
    let mut run = Run::on_memory(SnapshotCodecKind::Json);
    run.apply(Step::AppendA);
    let appended = run.vfs.trace().len();
    run.apply(Step::Sync);
    let at = run.vfs.trace().len();
    assert!(at > appended, "the sync leaves events");
    assert_eq!(run.model.barriered_lsn(at), 1);
    // Before the sync returned, the append's own return acknowledged nothing.
    assert_eq!(run.model.barriered_lsn(appended), 0);
}
