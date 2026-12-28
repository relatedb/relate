//! The defects only the sampled tier reaches (ADR-0985 decision 6): findings
//! of a kill inside a checkpoint the exhaustive tiers cannot continue past. Each is listed with its
//! ticket and admitted on a strict signature: the codec, the finding's kinds,
//! the persistence class and the text of the finding, the killed checkpoint's
//! epoch (no power cut between the kill and the finding) and the steps that
//! followed it, each alternative with the witness that reproduces it, so a
//! signature never carries a shape nobody observed and the list only shrinks.

use std::collections::{BTreeMap, BTreeSet};

use relate_storage::SnapshotCodecKind;
use relate_test_support::crash_vfs::Persistence;

use crate::driver::Located;
use crate::oracle::Kind;
use crate::sampled::Op;
use crate::sut::Step;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    PowerLoss,
    DirOrder,
}

impl Loss {
    fn of(persistence: &Persistence) -> Option<Self> {
        match persistence {
            Persistence::PowerLoss => Some(Self::PowerLoss),
            Persistence::DirOrder { .. } => Some(Self::DirOrder),
            Persistence::Kill
            | Persistence::Torn { .. }
            | Persistence::ZeroFill { .. }
            | Persistence::OutOfOrder { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Text {
    MissingNodesPart,
    MissingRelationshipsPart,
    ManifestMissing,
}

fn is_part(text: &str, dir: &str) -> bool {
    let Some(name) = text
        .strip_prefix("open failed: storage error: missing ")
        .and_then(|rest| rest.strip_prefix(dir))
        .and_then(|rest| rest.strip_suffix(".parquet"))
    else {
        return false;
    };
    let mut fields = name.split('-');
    let number = |field: Option<&str>| {
        field.is_some_and(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    number(fields.next())
        && number(fields.next())
        && fields
            .next()
            .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        && fields.next().is_none()
}

pub(crate) const SAMPLE_PART_HASH: &str = "0123456789abcdef0123456789abcdef";

impl Text {
    pub(crate) fn shown_by(self, detail: &str) -> bool {
        match self {
            Text::MissingNodesPart => is_part(detail, "nodes/"),
            Text::MissingRelationshipsPart => is_part(detail, "relationships/"),
            Text::ManifestMissing => {
                detail.contains("manifest.json is missing but snapshot object")
            }
        }
    }

    pub(crate) fn sample_detail(self) -> String {
        match self {
            Text::MissingNodesPart => {
                format!(
                    "open failed: storage error: missing nodes/5-100-{SAMPLE_PART_HASH}.parquet"
                )
            }
            Text::MissingRelationshipsPart => {
                format!(
                    "open failed: storage error: missing relationships/5-100-{SAMPLE_PART_HASH}.parquet"
                )
            }
            Text::ManifestMissing => {
                "manifest.json is missing but snapshot object nodes/x exists".into()
            }
        }
    }
}

/// One alternative of a signature with the sequence that shows it.
pub struct Alt<T: 'static> {
    pub value: T,
    pub witness: &'static [Op],
}

/// Where a fresh-store kill sits among the killed checkpoints of its epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fresh {
    /// The epoch's last killed checkpoint interrupted the store's first
    /// publication.
    Last,
    /// The first publication's killed checkpoint was followed by a further
    /// killed checkpoint (the later checkpoint the defect needs, itself
    /// killed).
    Earlier,
}

/// Where a defect's evidence is rooted.
#[derive(Clone, Copy)]
pub enum Root {
    /// The killed checkpoint's own recovery shows the defect, and a later
    /// finding belongs to it only when some killed checkpoint of its epoch
    /// shows it on the shorter sequence that ends there. The binding is by
    /// ticket, not by entry: two entries of one ticket (the vault's
    /// roll-forward loss, in its state-mismatch and refused-open shapes) share
    /// a root, and a kill whose own recovery shows either one roots both.
    Kill,
    /// The defect shows only after later steps, with no finding at the kill:
    /// a killed checkpoint of the epoch interrupted the store's first
    /// publication, the one kill this defect is known to follow, and a later
    /// checkpoint ran (the defect is that checkpoint's). Each position of
    /// that kill among the epoch's killed checkpoints has its witness.
    FreshStore(&'static [Alt<Fresh>]),
}

/// A defect only the sampled tier reaches, admitted on the product of its
/// alternatives. Each alternative carries its own witness, replayed by
/// `the_listed_sampled_defects_still_reproduce`.
pub struct SampledFailure {
    pub ticket: &'static str,
    pub summary: &'static str,
    pub codec: SnapshotCodecKind,
    pub kinds: &'static [Kind],
    pub root: Root,
    pub losses: &'static [Alt<Loss>],
    pub texts: &'static [Alt<Text>],
    /// The steps that may follow the killed checkpoint's restart before the
    /// finding's step (a power cut never does: that is a new epoch). Every
    /// entry lists every step a sampled epoch can hold, so today it constrains
    /// nothing but a step added to the alphabet: `later_names_every_step_a_sampled_epoch_can_hold` fails until
    /// the new step has a witness per entry.
    pub later: &'static [Alt<Step>],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kill {
    pub step: usize,
    pub op: usize,
    pub fresh_store: bool,
}

pub struct Judged<'a> {
    pub codec: SnapshotCodecKind,
    pub steps: &'a [Step],
    pub kills: &'a [Kill],
    pub roots: Option<&'a [&'static str]>,
}

pub fn after_the_kill<'a>(steps: &'a [Step], kills: &[Kill]) -> Option<&'a [Step]> {
    let kill = kills.last()?.step;
    let after = steps.get(kill + 2..)?;
    (!steps[kill..].contains(&Step::PowerCut)).then_some(after)
}

pub fn after_the_fresh_kill<'a>(steps: &'a [Step], kills: &[Kill]) -> Option<(&'a [Step], Fresh)> {
    let epoch = steps
        .iter()
        .rposition(|step| *step == Step::PowerCut)
        .map_or(0, |cut| cut + 1);
    let (index, kill) = kills
        .iter()
        .enumerate()
        .find(|(_, kill)| kill.fresh_store && kill.step >= epoch)?;
    let order = if index + 1 == kills.len() {
        Fresh::Last
    } else {
        Fresh::Earlier
    };
    Some((steps.get(kill.step + 2..)?, order))
}

/// Which alternatives of `entry` a finding shows, when it shows the entry.
pub struct Match<'a> {
    pub loss: Loss,
    pub text: Text,
    pub after: &'a [Step],
    /// For a fresh-store entry, where the first publication's kill sits.
    pub fresh: Option<Fresh>,
}

impl SampledFailure {
    /// How `located` matches this entry, if it does.
    pub fn matches<'a>(&self, judged: &Judged<'a>, located: &Located) -> Option<Match<'a>> {
        let finding = &located.finding;
        let expected_kinds: BTreeSet<Kind> = self.kinds.iter().copied().collect();
        if judged.codec != self.codec || finding.kinds != expected_kinds {
            return None;
        }
        let loss = Loss::of(&finding.persistence)?;
        let after = after_the_kill(judged.steps, judged.kills)?;
        let text = self
            .texts
            .iter()
            .map(|alt| alt.value)
            .find(|text| text.shown_by(&finding.detail))?;
        let admitted = self.losses.iter().any(|alt| alt.value == loss)
            && after
                .iter()
                .all(|step| self.later.iter().any(|alt| alt.value == *step));
        let (rooted, fresh) = match (self.root, judged.roots) {
            (Root::Kill, None) => (after.is_empty(), None),
            (Root::Kill, Some(roots)) => (roots.contains(&self.ticket), None),
            (Root::FreshStore(positions), _) => {
                match after_the_fresh_kill(judged.steps, judged.kills) {
                    Some((since, order))
                        if since.contains(&Step::Checkpoint)
                            && positions.iter().any(|alt| alt.value == order) =>
                    {
                        (true, Some(order))
                    }
                    _ => (false, None),
                }
            }
        };
        (admitted && rooted).then_some(Match {
            loss,
            text,
            after,
            fresh,
        })
    }
}

/// The listed entry `located` belongs to, if any.
pub fn listed(judged: &Judged<'_>, located: &Located) -> Option<&'static SampledFailure> {
    SAMPLED_FAILURES
        .iter()
        .find(|entry| entry.matches(judged, located).is_some())
}

/// How many power-cut stops each listed entry's ticket accounts for: a cut
/// whose image is itself a listed defect's finding stops the run (the cut
/// image recovers elsewhere, which is that defect), and every such stop is
/// counted, none silently skipped.
#[derive(Default)]
pub struct Attributions(BTreeMap<&'static str, usize>);

impl Attributions {
    pub fn record(&mut self, ticket: &'static str) {
        *self.0.entry(ticket).or_default() += 1;
    }

    #[cfg(feature = "parquet")]
    pub fn count(&self, ticket: &str) -> usize {
        self.0.get(ticket).copied().unwrap_or(0)
    }

    /// One line per ticket, for the end of the sampled test.
    pub fn report(&self) -> String {
        let parts: Vec<String> = self
            .0
            .iter()
            .map(|(ticket, count)| format!("{ticket}: {count}"))
            .collect();
        let listed = if parts.is_empty() {
            "none".to_string()
        } else {
            parts.join(", ")
        };
        format!("attributed cut stops: {listed}")
    }
}

pub const SAMPLED_FAILURES: [SampledFailure; 2] = [
    SampledFailure {
        ticket: "REL8-4190",
        summary: "Parquet's open removes the old part before the new manifest's rename is durable",
        codec: SnapshotCodecKind::Parquet,
        kinds: &[Kind::OpenFailed],
        root: Root::Kill,
        losses: &[Alt { value: Loss::PowerLoss, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::Checkpoint)] }, Alt { value: Loss::DirOrder, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8)] }],
        texts: &[Alt { value: Text::MissingNodesPart, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8)] }, Alt { value: Text::MissingRelationshipsPart, witness: &[Op::Plain(Step::AppendB), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 12)] }],
        later: &[
            Alt { value: Step::RotateRelaxed, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::RotateRelaxed), Op::Plain(Step::AppendA)] },
            Alt { value: Step::AppendA, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::AppendA)] },
            Alt { value: Step::AppendB, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::AppendB)] },
            Alt { value: Step::Sync, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::Sync)] },
            Alt { value: Step::Rotate, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::AppendA), Op::Plain(Step::Rotate)] },
            Alt { value: Step::Checkpoint, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::Restart, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint), Op::Killed(Step::Checkpoint, 8), Op::Plain(Step::Restart), Op::Plain(Step::AppendA)] },
        ],
    },
    SampledFailure {
        ticket: "REL8-4198",
        summary: "Parquet: a checkpoint killed in the store's first publication, then a later checkpoint, leaves parts with no durable manifest",
        codec: SnapshotCodecKind::Parquet,
        kinds: &[Kind::OpenFailed],
        root: Root::FreshStore(&[
            Alt { value: Fresh::Last, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)] },
            Alt { value: Fresh::Earlier, witness: &[Op::Plain(Step::AppendA), Op::Plain(Step::Rotate), Op::Killed(Step::Checkpoint, 4), Op::Killed(Step::Checkpoint, 1)] },
        ]),
        losses: &[Alt { value: Loss::PowerLoss, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)] }, Alt { value: Loss::DirOrder, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)] }],
        texts: &[Alt { value: Text::ManifestMissing, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)] }],
        later: &[
            Alt { value: Step::RotateRelaxed, witness: &[Op::Plain(Step::AppendA), Op::Killed(Step::Checkpoint, 10), Op::Plain(Step::RotateRelaxed), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::AppendA, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::AppendB, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendB), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::Sync, witness: &[Op::Plain(Step::AppendA), Op::Killed(Step::Checkpoint, 10), Op::Plain(Step::Sync), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::Rotate, witness: &[Op::Plain(Step::AppendA), Op::Killed(Step::Checkpoint, 10), Op::Plain(Step::Rotate), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::Checkpoint, witness: &[Op::Killed(Step::Checkpoint, 4), Op::Plain(Step::AppendA), Op::Plain(Step::Checkpoint)] },
            Alt { value: Step::Restart, witness: &[Op::Plain(Step::AppendA), Op::Killed(Step::Checkpoint, 10), Op::Plain(Step::Restart), Op::Plain(Step::Checkpoint)] },
        ],
    },
];
