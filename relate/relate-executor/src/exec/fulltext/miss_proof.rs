//! The exact-miss proof (ADR-0954): a query for one unqualified exact term
//! answers empty without a corpus rebuild when the stale cached corpus and
//! every node the slot's edit journal names both lack the term.

use super::query::Group;
use super::Analyzer;
use crate::fulltext_corpus::FulltextCorpusKey;
use crate::graph::StaleCorpus;
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;

/// Whether `group` is provably empty: one unqualified exact term that the
/// stale corpus holds no posting for and no journaled node holds in any
/// indexed property at the reader's snapshot, on a view that reads exact
/// committed base state ([`ExecGraph::sees_exact_base_stats`]). `false` is never a verdict, only
/// "rank it": any other query shape, a reader with uncommitted writes, a slot
/// without a usable journal. No hit is ever scored against a stale corpus.
pub(super) fn proves_exact_miss(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    index: Analyzer,
    group: &Group,
) -> relate_core::Result<bool> {
    let Some(term) = group.sole_unqualified_exact_term() else {
        return Ok(false);
    };
    if !graph.sees_exact_base_stats() {
        return Ok(false);
    }
    let key = FulltextCorpusKey::from_detail(detail, index);
    let Some(StaleCorpus { corpus, edited }) = graph
        .base()
        .fulltext_stale_corpus(&key, graph.snapshot_ts())
    else {
        return Ok(false);
    };
    // A write window that opened while the journal was read may not be in it.
    if !graph.sees_exact_base_stats() {
        return Ok(false);
    }
    if corpus
        .fields
        .iter()
        .any(|field| field.stats.postings.contains_key(term))
    {
        return Ok(false);
    }
    for field in &corpus.fields {
        graph.cancel_tick()?;
        let name = relate_names::unresolved(relate_names::SmallName::from_name(&field.property));
        let mut values = vec![None; edited.len()];
        graph.node_prop_batch(&edited, &name, &mut values);
        for value in values.iter().flatten() {
            // The rebuild tokenizes the same value, so a refusal here is the
            // refusal the rebuild would raise.
            let tokens = index.value_positioned_tokens(value)?;
            if tokens.tokens.iter().any(|token| token.term == term) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
