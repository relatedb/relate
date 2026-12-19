//! The fulltext k-way merge: ranks every compiled query shape — `MUST`,
//! `SHOULD`, `MUST NOT`, nested parenthesized boolean groups, field groups,
//! exact terms, fuzzy expansions, wildcards, exact phrases, and boosts —
//! over the leaves' document-ordered posting streams straight into the top
//! window.
//!
//! Query compilation and per-document boolean-tree evaluation live in the
//! sibling [`super::bool_tree`] module. Here, [`Frontier`] yields each document
//! once with every matching `(cursor, addend)` in query order (leaf, then
//! field, then alternative), [`DocFold`] accumulates per-leaf scores in
//! exact walk order, and [`merge`] offers admitted survivors to the top
//! window behind the inner filter's gate.

use std::cmp::Reverse;

use relate_core::Result;

use super::bool_tree::{compile, Cursor, EvalGroup, LeafScores};
use super::query::Group;
use super::restrict::allowed_docs;
use super::{DocHeap, DOC_HEAP_SLOT_BYTES};
use crate::exec::candidates::TopWindow;
use crate::exec::search_filters::{entity_filters_pass, PreparedSearchFilter};
use crate::fulltext_corpus::Corpus;
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;

/// The cursor count from which [`Frontier`] maintains a min-heap index.
pub(super) const HEAP_FROM: usize = 16;

/// Paired per-cursor heap footprint owned by [`Frontier`] (`heads` slot plus
/// worst-case `heap` entry), charged beside each [`Cursor`] during compilation
/// (ADR-0463).
const FRONTIER_ENTRY_BYTES: u64 =
    std::mem::size_of::<Option<(u32, f64)>>() as u64 + DOC_HEAP_SLOT_BYTES;

/// The streams' current `(doc, addend)` heads, answering "which cursors sit on
/// the smallest document": every cursor's live head sits in `heads`, backed by
/// a linear scan while there are few cursors (the common query, cheaper than
/// any heap) and an optional min-heap index past [`HEAP_FROM`].
struct Frontier {
    heads: Vec<Option<(u32, f64)>>,
    heap: Option<DocHeap>,
}

impl Frontier {
    fn new(cursors: &mut [Cursor<'_>]) -> Self {
        let heads: Vec<Option<(u32, f64)>> = cursors.iter_mut().map(|c| c.stream.next()).collect();
        let heap = (heads.len() >= HEAP_FROM).then(|| {
            heads
                .iter()
                .enumerate()
                .filter_map(|(at, head)| head.map(|(doc, _)| Reverse((doc, at))))
                .collect()
        });
        Self { heads, heap }
    }

    /// The smallest document any cursor sits on, with `(cursor, addend)` pairs
    /// (ascending by cursor) in `at_doc`, advancing each yielded cursor
    /// atomically before returning.
    fn take_next(
        &mut self,
        cursors: &mut [Cursor<'_>],
        at_doc: &mut Vec<(usize, f64)>,
    ) -> Option<u32> {
        at_doc.clear();
        let Self { heads, heap } = self;
        let doc = if let Some(heap) = heap {
            let Reverse((doc, first)) = heap.pop()?;
            Self::push_head(heads, at_doc, first);
            while heap.peek().is_some_and(|&Reverse((head, _))| head == doc) {
                let Reverse((_, at)) = heap.pop().expect("peek confirmed a matching head");
                Self::push_head(heads, at_doc, at);
            }
            doc
        } else {
            let min_doc = heads
                .iter()
                .filter_map(|head| head.map(|(doc, _)| doc))
                .min()?;
            for (at, head) in heads.iter().enumerate() {
                if let Some((doc, addend)) = *head {
                    if doc == min_doc {
                        at_doc.push((at, addend));
                    }
                }
            }
            min_doc
        };
        for &(at, _) in at_doc.iter() {
            let next = cursors[at].stream.next();
            heads[at] = next;
            if let (Some(heap), Some((next_doc, _))) = (&mut *heap, next) {
                heap.push(Reverse((next_doc, at)));
            }
        }
        Some(doc)
    }

    fn push_head(heads: &[Option<(u32, f64)>], at_doc: &mut Vec<(usize, f64)>, at: usize) {
        let (_, addend) =
            heads[at].expect("a cursor popped from the heap carries its head in `heads`");
        at_doc.push((at, addend));
    }
}

/// Rank `group` through `window`: the one scan behind the SEARCH clause
/// and the `db.index.fulltext.query*` procedures.
pub(super) fn rank_streamed(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    corpus: &Corpus,
    group: &Group,
    mut window: TopWindow,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<Vec<(i64, f64)>> {
    // An identity allowlist (an inner `id(n) IN ...` or a pre-bound entity)
    // narrows every cursor to its documents, so only those postings are read.
    let allowed = allowed_docs(corpus, detail, filters);
    if allowed.as_ref().is_some_and(Vec::is_empty) {
        return Ok(Vec::new());
    }
    let mut compiled = compile(graph, corpus, group, FRONTIER_ENTRY_BYTES)?;
    if let Some(allowed) = &allowed {
        compiled.cursors = std::mem::take(&mut compiled.cursors)
            .into_iter()
            .map(|cursor| Cursor {
                stream: cursor.stream.restricted_to(allowed),
                ..cursor
            })
            .collect();
    }
    // A required leaf nothing can satisfy empties the intersection before
    // any posting entry is read.
    if compiled
        .eval
        .has_unsatisfiable_must(&|leaf| compiled.cursors.iter().any(|c| c.leaf == leaf))
    {
        return Ok(Vec::new());
    }
    // The scan's work facts (ADR-0897 §9): per-leaf matching documents
    // read and documents the boolean algebra admitted for scoring.
    let mut work = crate::metrics::FulltextScanCounters::default();
    let streamed = merge(
        &Scan {
            graph,
            detail,
            corpus,
            eval_root: &compiled.eval,
            leaf_boosts: &compiled.leaf_boosts,
            filters,
        },
        &mut compiled.cursors,
        &mut window,
        &mut work,
    );
    // Computed only while a PROFILE arm is armed (the closure rule of
    // [`crate::exec::count_fulltext_scan`]); the corpus-resolve half counts
    // at the memo.
    crate::exec::count_fulltext_scan(|| work);
    streamed?;
    Ok(window.into_sorted_rows())
}

/// What the merge reads besides its cursors and window.
struct Scan<'a, 'g> {
    graph: &'a ExecGraph<'g>,
    detail: &'a IndexDetailSpec,
    corpus: &'a Corpus,
    eval_root: &'a EvalGroup,
    leaf_boosts: &'a [f64],
    filters: &'a [PreparedSearchFilter<'a>],
}

struct OpenLeaf {
    leaf: usize,
    field: usize,
    field_sum: f64,
    contribution: f64,
}

pub(super) struct DocFold<'a> {
    open: Option<OpenLeaf>,
    leaf_boosts: &'a [f64],
    leaf_scores: &'a mut LeafScores,
}

impl<'a> DocFold<'a> {
    pub(super) fn new(leaf_boosts: &'a [f64], leaf_scores: &'a mut LeafScores) -> Self {
        Self {
            open: None,
            leaf_boosts,
            leaf_scores,
        }
    }

    pub(super) fn add(&mut self, leaf: usize, field: usize, addend: f64) {
        match &mut self.open {
            Some(open) if open.leaf == leaf => {
                if open.field != field {
                    open.contribution += open.field_sum;
                    open.field = field;
                    open.field_sum = 0.0;
                }
                open.field_sum += addend;
            }
            _ => {
                self.close_leaf();
                self.open = Some(OpenLeaf {
                    leaf,
                    field,
                    field_sum: 0.0 + addend,
                    contribution: 0.0,
                });
            }
        }
    }

    fn close_leaf(&mut self) {
        if let Some(open) = self.open.take() {
            let contribution = open.contribution + open.field_sum;
            let score = contribution * self.leaf_boosts[open.leaf];
            self.leaf_scores.record(open.leaf, score);
        }
    }

    pub(super) fn finish(mut self) {
        self.close_leaf();
    }
}

fn merge(
    scan: &Scan<'_, '_>,
    cursors: &mut [Cursor<'_>],
    window: &mut TopWindow,
    work: &mut crate::metrics::FulltextScanCounters,
) -> Result<()> {
    // The cursors on one document come out in cursor order, which is
    // query order.
    let mut frontier = Frontier::new(cursors);
    // Positioning read each source's first entry; a required leaf none of
    // whose sources has a document (a phrase whose terms never line up)
    // ends the scan here.
    if scan.eval_root.has_unsatisfiable_must(&|leaf| {
        cursors
            .iter()
            .zip(&frontier.heads)
            .any(|(c, head)| c.leaf == leaf && head.is_some())
    }) {
        return Ok(());
    }
    let kind = scan.detail.entity_kind();
    let mut leaf_scores = LeafScores::new(scan.leaf_boosts.len());
    let mut at_doc: Vec<(usize, f64)> = Vec::new();
    while let Some(doc) = frontier.take_next(cursors, &mut at_doc) {
        leaf_scores.clear();
        {
            let mut fold = DocFold::new(scan.leaf_boosts, &mut leaf_scores);
            for &(at, addend) in &at_doc {
                let cursor = &cursors[at];
                fold.add(cursor.leaf, cursor.field, addend);
            }
            fold.finish();
        }
        work.postings_read += at_doc.len() as u64;
        let Some(score) = scan.eval_root.eval(&leaf_scores) else {
            continue;
        };
        work.docs_scored += 1;
        let id = scan.corpus.docs[doc as usize];
        // The lazy gate (ADR-0705, the vector scan's own): a row the
        // window would not keep never reads its properties.
        window.push_if_passes(score, id, || {
            entity_filters_pass(scan.graph, kind, id, scan.filters)
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_fold_accumulates_fields_and_leaves_in_order() {
        let boosts = [2.0, 3.0];
        let mut scores = LeafScores::new(boosts.len());
        let mut fold = DocFold::new(&boosts, &mut scores);
        fold.add(0, 0, 1.5);
        fold.add(0, 0, 0.5);
        fold.add(0, 1, 2.0);
        fold.add(1, 0, 4.0);
        fold.finish();
        assert_eq!(scores.get(0), Some(8.0));
        assert_eq!(scores.get(1), Some(12.0));

        scores.clear();
        DocFold::new(&boosts, &mut scores).finish();
        assert_eq!(scores.get(0), None);
        assert_eq!(scores.get(1), None);
    }
}
