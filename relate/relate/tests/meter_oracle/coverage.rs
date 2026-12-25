//! The coverage assertion (ADR-1051): a declared breaker's meter must grow
//! with its real retained peak.
//!
//! For a Breaker run at `BASE` and `LARGE` rows, with `real` the net
//! allocator peak of the plain run and `meter` the statement ledger's peak:
//!
//! `rel = (Δmeter ÷ max(meter0, F)) ÷ (Δreal ÷ real0)`, `F` = 64 KiB.
//!
//! A breaker whose real peak grew at least [`MIN_REAL_GROWTH`]x must have
//! `rel >= `[`MIN_REL`]. A breaker below the growth precondition is not
//! judged and is reported by name. The breakers that miss today sit in
//! [`KNOWN_UNCHARGED`], a list that only shrinks:
//!
//! - a listed case that now meets the rule FAILS: remove its entry, in the
//!   PR that fixed it;
//! - an unlisted Breaker that misses FAILS: it retains without charging;
//! - adding an entry is a regression, not a fix; a reviewer rejects a diff
//!   that grows [`KNOWN_UNCHARGED`].

use crate::corpus::{Case, CaseId, BASE, LARGE};
use crate::flatness::{row_problems, ticket_is_well_formed, Row};
use crate::report::{ratio, Measurement};
use crate::vocabulary::Role;

/// The real peak must have grown at least this much to judge a case.
pub const MIN_REAL_GROWTH: f64 = 3.0;
/// ADR-1051's floor `F`: a meter below it is judged as if it read this.
pub const METER_FLOOR_BYTES: u64 = 64 << 10;
/// The lowest `rel` a judged Breaker may read.
pub const MIN_REL: f64 = 0.5;

/// One Breaker that is known to retain without charging in proportion.
pub struct KnownUncharged {
    pub case: CaseId,
    /// The ticket that owns the fix, `REL8-<digits>`.
    pub ticket: &'static str,
    pub reason: &'static str,
}

/// The shrink-only list. Do not add to it.
pub const KNOWN_UNCHARGED: &[KnownUncharged] = &[
    KnownUncharged {
        case: CaseId::ShortestPath,
        ticket: "REL8-4362",
        reason: "the meter falls from 192,546 B to 546 B while the real peak grows 15.7x",
    },
    KnownUncharged {
        case: CaseId::IndexBuild,
        ticket: "REL8-4363",
        reason: "the index build retains in proportion to the rows and charges nothing as it grows",
    },
    KnownUncharged {
        case: CaseId::ListComprehension,
        ticket: "REL8-4364",
        reason: "the comprehension's result list is retained and its meter stays at 104 B",
    },
    KnownUncharged {
        case: CaseId::ReduceList,
        ticket: "REL8-4365",
        reason: "the reduced list is retained and its meter stays at 104 B",
    },
];

/// One Breaker's figures at `BASE` and `LARGE`.
#[derive(Clone, Copy)]
pub struct Coverage {
    pub case: CaseId,
    pub real0: u64,
    pub real1: u64,
    pub meter0: u64,
    pub meter1: u64,
}

/// What the rule says about one Breaker.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Not judged: the real peak grew less than [`MIN_REAL_GROWTH`]x
    /// (`Some(growth)`) or has no net base peak (`None`).
    NotJudged(Option<f64>),
    Met(f64),
    Missed(f64),
}

impl Coverage {
    /// `real1 / real0`; `None` without a net base peak.
    pub fn real_growth(&self) -> Option<f64> {
        ratio(self.real1, self.real0)
    }

    pub fn verdict(&self) -> Verdict {
        let growth = self.real_growth();
        if growth.is_none_or(|g| g < MIN_REAL_GROWTH) {
            return Verdict::NotJudged(growth);
        }
        let d_meter = self.meter1 as f64 - self.meter0 as f64;
        let d_real = self.real1 as f64 - self.real0 as f64;
        let rel =
            (d_meter / self.meter0.max(METER_FLOOR_BYTES) as f64) / (d_real / self.real0 as f64);
        if rel >= MIN_REL {
            Verdict::Met(rel)
        } else {
            Verdict::Missed(rel)
        }
    }

    pub fn rel(&self) -> Option<f64> {
        match self.verdict() {
            Verdict::Met(rel) | Verdict::Missed(rel) => Some(rel),
            Verdict::NotJudged(_) => None,
        }
    }
}

/// The figures of every Breaker, in corpus order.
pub fn coverages(rows: &[Measurement]) -> Vec<Coverage> {
    rows.iter()
        .filter(|base| base.scale == BASE && base.role == Role::Breaker)
        .map(|base| {
            let large = rows
                .iter()
                .find(|m| m.case == base.case && m.scale == LARGE)
                .expect("every case runs at the largest scale");
            Coverage {
                case: base.case,
                real0: base.net().bytes(),
                real1: large.net().bytes(),
                meter0: base.meter_peak_bytes,
                meter1: large.meter_peak_bytes,
            }
        })
        .collect()
}

/// What a red coverage assertion tells whoever hit it (ADR-1051).
pub fn remediation() -> String {
    relate_test_support::remediation::block(
        "memory meter coverage",
        "ADR-1051 (ADR-0969 point 4, ADR-0463): a declared breaker's meter must grow with what it really retains; a breaker that holds memory without charging it lets a statement exceed its cap unseen.",
        "an unlisted breaker below the rule retains without charging: charge the retained structure through the workspace ledger. A listed case that now meets the rule: remove its KNOWN_UNCHARGED entry. Never lower MIN_REL, add a list entry, or drop a case to pass.",
        "the meter is right and the rule is wrong for this operator: decide it in an ADR and ask the human driver; an entry needs its own ticket and a reviewer's agreement, and the list only shrinks.",
    )
}

fn figures(c: &Coverage) -> String {
    format!(
        "real {} B at {BASE} rows and {} B at {LARGE}, meter {} B and {} B",
        c.real0, c.real1, c.meter0, c.meter1
    )
}

/// Every message for a Breaker that breaks the rule or its list standing;
/// empty when the corpus is where the list says it is.
pub fn violations(covs: &[Coverage], list: &[KnownUncharged]) -> Vec<String> {
    let mut found = Vec::new();
    for c in covs {
        let entry = list.iter().find(|e| e.case == c.case);
        match (c.verdict(), entry) {
            (Verdict::Missed(rel), None) => found.push(format!(
                "{:?} is a declared breaker whose meter does not grow with its real peak: \
                 rel {rel:.2} < {MIN_REL} ({}). The rule (ADR-1051): when the real peak grows \
                 {MIN_REAL_GROWTH}x or more, rel must be at least {MIN_REL}. Fix: charge the \
                 retained structure through the workspace ledger. Escalate: an entry in \
                 KNOWN_UNCHARGED needs its own ticket and a reviewer's agreement.",
                c.case,
                figures(c)
            )),
            (Verdict::Met(rel), Some(e)) => found.push(format!(
                "{:?} now meets the coverage rule (rel {rel:.2} >= {MIN_REL}; {}): the fix for \
                 {} landed. Remove its entry from KNOWN_UNCHARGED in meter_oracle/coverage.rs; \
                 the list may only shrink.",
                c.case,
                figures(c),
                e.ticket
            )),
            _ => {}
        }
    }
    found
}

/// The Breakers the rule did not judge, by name, with why.
pub fn not_judged(covs: &[Coverage]) -> Vec<String> {
    covs.iter()
        .filter_map(|c| match c.verdict() {
            Verdict::NotJudged(Some(g)) => Some(format!(
                "{:?}: real peak grew {g:.2}x, under {MIN_REAL_GROWTH}x",
                c.case
            )),
            Verdict::NotJudged(None) => {
                Some(format!("{:?}: no net real peak at {BASE} rows", c.case))
            }
            Verdict::Met(_) | Verdict::Missed(_) => None,
        })
        .collect()
}

pub fn print_coverage(covs: &[Coverage]) {
    println!(
        "\ncoverage (ADR-1051): rel = (dmeter / max(meter0, {} KiB)) / (dreal / real0), {BASE} -> {LARGE}",
        METER_FLOOR_BYTES >> 10
    );
    for c in covs {
        let rel = c
            .rel()
            .map_or("not judged".to_string(), |r| format!("{r:.2}"));
        println!(
            "{:<22} real {:>12} -> {:>12}  meter {:>12} -> {:>12}  rel {rel}",
            format!("{:?}", c.case),
            c.real0,
            c.real1,
            c.meter0,
            c.meter1
        );
    }
    for line in not_judged(covs) {
        println!("not judged: {line}");
    }
}

/// The list's own invariants against the corpus: empty when well formed.
/// The row checks are the flatness lists' (`row_problems`), for Breakers.
pub fn check_list(list: &[KnownUncharged], corpus: &[Case]) -> Vec<String> {
    let rows: Vec<Row> = list
        .iter()
        .map(|e| Row {
            case: e.case,
            reason: e.reason,
        })
        .collect();
    let mut found = row_problems("KNOWN_UNCHARGED", &rows, corpus, Role::Breaker);
    found.extend(
        list.iter()
            .filter(|e| !ticket_is_well_formed(e.ticket))
            .map(|e| format!("{:?}: ticket {:?} is not REL8-<digits>", e.case, e.ticket)),
    );
    found
}
