//! Disjunction union serves for the candidate funnel (LABS-1083): per-arm
//! crossover classification, plain-`LIMIT` early-decline gating, deferred
//! label scans for partially-indexed unions, and tiered-set deduplication.

use std::collections::BTreeMap;

use relate_core::{NodeId, Result};
use relate_ir::DisjunctionArms;

use crate::overlay::ExecGraph;
use crate::tiered_set::{id_word, TieredWordSet, WordHash};

use super::Seek;

/// Per-arm source for a disjunction union serve: either an index-served id list
/// or a label list deferred to a label scan on a crossover-declined arm.
pub(super) enum ArmSource {
    Served(Vec<NodeId>),
    Scan(Vec<String>),
}

/// Result of attempting a per-arm disjunction union for one seek:
/// - `Full`: every arm was index-served (no label scan needed).
/// - `Partial`: at least one arm was index-served while at least one sibling
///   arm exceeded ADR-0493's crossover gate; its label scans stay deferred so
///   `Prepared::first_answered` can prefer a later fully-served seek first.
pub(super) enum UnionAttempt {
    Full(Vec<NodeId>),
    Partial(Vec<ArmSource>),
}

/// The disjunction fold's union serve (LABS-1083): every arm's label set
/// is a static conjunction, so the seek answers as the union of the
/// per-arm keyed postings — consult each disjunct arm's index in turn,
/// accumulate into one id set deduplicated by `NodeId` through
/// [`union_dedup`] (a node carrying two disjunct labels yields ONE
/// candidate; the `Or` predicate yields each node once).
///
/// An arm with no serving index declines the whole union, as does a union
/// where every arm exceeds ADR-0493's crossover threshold. Under a plain
/// `SKIP+LIMIT` cap (`plain_want`, no `ORDER BY` / `DISTINCT`), when at least
/// one arm is crossover-declined (high match density) and the store is not
/// dominated by unrelated labels, declining before materializing any arm
/// avoids building and sorting thousands of candidates just to emit `want`
/// rows. Selective disjunctions (zero declined arms) and unrelated-label-heavy
/// stores still take the indexed union.
pub(super) fn seek_union(
    graph: &ExecGraph<'_>,
    seek: &Seek,
    arms: &DisjunctionArms<'_>,
    plain_want: Option<usize>,
) -> Result<Option<UnionAttempt>> {
    // Phase 1: classify each arm's crossover once (O(log N) posting-length
    // probe, zero materialization).
    let mut declined_rows: u64 = 0;
    let arm_states: Vec<(Vec<String>, bool)> = arms
        .arms()
        .map(|arm| {
            // Map-bridge: the graph's label lookups stay String-keyed; one
            // arm's labels render once per candidate selection, at the graph
            // call itself — the arms stay the classifier's borrowed views.
            let labels: Vec<String> = arm.map(|label| label.to_string()).collect();
            let declined = match seek.crossover_declined_rows(graph, &labels) {
                Some(rows) => {
                    declined_rows = declined_rows.saturating_add(rows);
                    true
                }
                None => false,
            };
            (labels, declined)
        })
        .collect();

    if let Some(want) = plain_want {
        if declined_rows > 0
            && (want as u64).saturating_mul(4) < declined_rows
            && graph.base().approx_node_count() <= declined_rows.saturating_mul(4)
        {
            return Ok(None);
        }
    }

    // Phase 2: serve non-declined arms via index without re-running the
    // crossover probe; defer label scans for declined arms until the union
    // is actually selected.
    let mut plan: Vec<ArmSource> = Vec::with_capacity(arm_states.len());
    for (labels, declined) in arm_states {
        if declined {
            plan.push(ArmSource::Scan(labels));
        } else if let Some(ids) = seek.serve(graph, &labels, None) {
            plan.push(ArmSource::Served(ids.into_ids()));
        } else {
            return Ok(None);
        }
    }
    if !plan
        .iter()
        .any(|source| matches!(source, ArmSource::Served(_)))
    {
        return Ok(None);
    }
    if plan
        .iter()
        .any(|source| matches!(source, ArmSource::Scan(_)))
    {
        return Ok(Some(UnionAttempt::Partial(plan)));
    }
    materialize_union(graph, plan).map(|ids| Some(UnionAttempt::Full(ids)))
}

/// Materialize a prepared disjunction union plan, running deferred per-arm
/// label scans only when the plan is actually chosen.
pub(super) fn materialize_union(
    graph: &ExecGraph<'_>,
    plan: Vec<ArmSource>,
) -> Result<Vec<NodeId>> {
    let empty_props = BTreeMap::new();
    let per_arm = plan.into_iter().map(|source| match source {
        ArmSource::Served(ids) => ids,
        ArmSource::Scan(labels) => graph
            .lookup_nodes_upto(&labels, &empty_props, None)
            .expect("an arm's labels are non-empty: lookup_nodes always serves"),
    });
    union_dedup(per_arm)
}

/// The union of the per-arm served answers, deduplicated by node id and
/// ascending — the one per-arm union spelling every disjunction serve
/// reads (the keyed seek union and the scan tail's per-arm property
/// lookup alike). The dedup set is the tiered word set (ADR-0522): its
/// inline tier holds the common keyed case's handful of ids
/// allocation-free; ids enter it as [`id_word`]s.
pub(super) fn union_dedup(served: impl Iterator<Item = Vec<NodeId>>) -> Result<Vec<NodeId>> {
    let mut seen = TieredWordSet::new(WordHash::Id);
    let mut ids = Vec::new();
    for arm_ids in served {
        for id in arm_ids {
            if seen.insert(id_word(id), "union")? {
                ids.push(id);
            }
        }
    }
    ids.sort_unstable();
    Ok(ids)
}
