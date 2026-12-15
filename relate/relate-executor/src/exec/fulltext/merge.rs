//! The fulltext rank: every clause shape — `MUST`/`SHOULD`/`MUST NOT`,
//! exact terms, fuzzy expansions, wildcards, exact phrases, boosts, field
//! prefixes — ranked by one k-way merge over the clauses' document-ordered
//! posting streams straight into the top window.
//!
//! Each clause resolves into one stream per `(field, alternative)` source
//! ([`super::scoring::field_sources`]); a heap of the streams' heads yields
//! each document once with every source positioned on it, in query order
//! (clause, then field, then alternative — the key order the heap breaks
//! ties by). The document is admitted by the boolean algebra over its
//! matching clauses, scored by the walk's fold, and offered to the window
//! behind the inner filter's gate. Nothing proportional to a posting list
//! is allocated: the only state is one cursor per source.
//!
//! A document's score is `0.0` plus, per matching clause in query order,
//! the clause's contribution times its boost; a clause's contribution is
//! `0.0` plus its field sums in field order, each field sum `0.0` plus the
//! field's alternatives in resolution order. Every addend is one
//! [`super::scoring::bm25_score`] call over the same inputs the walk used,
//! so scores are bit-identical to it.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use relate_core::Result;

use super::query::{Clause, Occur};
use super::scoring::{field_sources, resolve_clause, Source};
use crate::exec::candidates::TopWindow;
use crate::exec::search_filters::{entity_filters_pass, PreparedSearchFilter};
use crate::fulltext_corpus::Corpus;
use crate::memory::vec_heap_exact;
use crate::overlay::ExecGraph;
use crate::redo::IndexDetailSpec;

/// One source's stream beside the clause and field it contributes to and
/// the document it currently sits on with that document's addend.
struct Cursor<'a> {
    clause: usize,
    field: usize,
    head: Option<(u32, f64)>,
    stream: Source<'a>,
}

impl<'a> Cursor<'a> {
    fn new(clause: usize, field: usize, mut stream: Source<'a>) -> Self {
        Self {
            clause,
            field,
            head: stream.next(),
            stream,
        }
    }
}

/// The streams' current heads, answering "which cursors sit on the
/// smallest document": a linear scan over the heads while there are few
/// cursors (the common query, cheaper than any heap), a heap of them past
/// [`HEAP_FROM`] (a many-clause or fuzzy-heavy query).
enum Frontier {
    Scan(Vec<u32>),
    Heap(BinaryHeap<Reverse<(u32, usize)>>),
}

/// The cursor count from which the frontier is a heap.
const HEAP_FROM: usize = 16;

/// No clause or field yet.
const NONE: usize = usize::MAX;

/// A scan head with no document left.
const EXHAUSTED: u32 = u32::MAX;

impl Frontier {
    fn new(heads: Vec<Option<u32>>) -> Self {
        if heads.len() < HEAP_FROM {
            return Frontier::Scan(heads.iter().map(|h| h.unwrap_or(EXHAUSTED)).collect());
        }
        Frontier::Heap(
            heads
                .iter()
                .enumerate()
                .filter_map(|(at, head)| head.map(|doc| Reverse((doc, at))))
                .collect(),
        )
    }

    /// The smallest document any cursor sits on, with those cursors
    /// (ascending) in `at_doc`; every one must then be [`Self::put`] back.
    fn take_next(&mut self, at_doc: &mut Vec<usize>) -> Option<u32> {
        at_doc.clear();
        match self {
            Frontier::Scan(heads) => {
                // One pass: a smaller head restarts the collection.
                let mut doc = EXHAUSTED;
                for (at, &head) in heads.iter().enumerate() {
                    if head < doc {
                        doc = head;
                        at_doc.clear();
                        at_doc.push(at);
                    } else if head == doc && head != EXHAUSTED {
                        at_doc.push(at);
                    }
                }
                (doc != EXHAUSTED).then_some(doc)
            }
            Frontier::Heap(heap) => {
                let &Reverse((doc, _)) = heap.peek()?;
                while let Some(&Reverse((head, at))) = heap.peek() {
                    if head != doc {
                        break;
                    }
                    heap.pop();
                    at_doc.push(at);
                }
                Some(doc)
            }
        }
    }

    /// Cursor `at` advanced to `head` (`None` once exhausted).
    fn put(&mut self, at: usize, head: Option<u32>) {
        match self {
            Frontier::Scan(heads) => heads[at] = head.unwrap_or(EXHAUSTED),
            Frontier::Heap(heap) => {
                if let Some(doc) = head {
                    heap.push(Reverse((doc, at)));
                }
            }
        }
    }
}

/// Rank `clauses` through `window`: the one scan behind the SEARCH clause
/// and the `db.index.fulltext.query*` procedures.
pub(super) fn rank_streamed(
    graph: &ExecGraph<'_>,
    detail: &IndexDetailSpec,
    corpus: &Corpus,
    clauses: &[Clause],
    mut window: TopWindow,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<Vec<(i64, f64)>> {
    let mut cursors: Vec<Cursor<'_>> = Vec::new();
    for (clause_at, clause) in clauses.iter().enumerate() {
        for (field, field_match) in resolve_clause(clause, corpus) {
            let sources = field_sources(graph, &field_match, &corpus.fields[field])?;
            // The cursor table holds one cursor per source for the whole
            // merge, up to a clause x field x alternative per clause:
            // checked before it grows (ADR-0463).
            graph.check_expression_allocation(vec_heap_exact(
                cursors.len() + sources.len(),
                std::mem::size_of::<Cursor<'_>>() as u64,
            ))?;
            cursors.extend(
                sources
                    .into_iter()
                    .map(|source| Cursor::new(clause_at, field, source)),
            );
        }
    }
    // The scan's work facts (ADR-0897 §9): per-clause matching documents
    // read and documents the boolean algebra admitted for scoring.
    let mut work = crate::metrics::FulltextScanCounters::default();
    let streamed = merge(
        &mut Scan {
            graph,
            detail,
            corpus,
            clauses,
            filters,
        },
        &mut cursors,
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
    clauses: &'a [Clause],
    filters: &'a [PreparedSearchFilter<'a>],
}

/// One document's accumulation over the cursors sitting on it, in query
/// order: the walk's score fold and the boolean algebra's tallies of the
/// distinct clauses that matched.
///
/// A clause's contribution is `0.0` plus its field sums in field order,
/// each field sum `0.0` plus the field's alternatives in resolution order;
/// the score is `0.0` plus each matching clause's contribution times its
/// boost, clauses in query order.
struct DocFold {
    score: f64,
    contribution: f64,
    field_sum: f64,
    /// The `(clause, field)` of the last addend; `NONE` before the first.
    clause: usize,
    field: usize,
    clauses_matched: u64,
    musts: usize,
    shoulds: usize,
    must_not: bool,
}

impl DocFold {
    fn new() -> Self {
        Self {
            score: 0.0,
            contribution: 0.0,
            field_sum: 0.0,
            clause: NONE,
            field: NONE,
            clauses_matched: 0,
            musts: 0,
            shoulds: 0,
            must_not: false,
        }
    }

    /// Fold in one cursor's addend; cursors arrive in ascending order.
    fn add(&mut self, clauses: &[Clause], clause: usize, field: usize, addend: f64) {
        if clause != self.clause {
            self.close_clause(clauses);
            self.count(clauses, clause);
        } else if field != self.field {
            self.contribution += self.field_sum;
            self.field_sum = 0.0;
        }
        self.clause = clause;
        self.field = field;
        self.field_sum += addend;
    }

    /// Fold the open clause's last field sum into its contribution and add
    /// that, boosted, to the score.
    fn close_clause(&mut self, clauses: &[Clause]) {
        if self.clause != NONE {
            self.contribution += self.field_sum;
            self.score += self.contribution * clauses[self.clause].boost;
            self.contribution = 0.0;
            self.field_sum = 0.0;
        }
    }

    /// A clause matched the document for the first time.
    fn count(&mut self, clauses: &[Clause], clause: usize) {
        self.clauses_matched += 1;
        match clauses[clause].occur {
            Occur::Must => self.musts += 1,
            Occur::Should => self.shoulds += 1,
            Occur::MustNot => self.must_not = true,
        }
    }

    /// Close the last clause: the document's score.
    fn finish(&mut self, clauses: &[Clause]) -> f64 {
        self.close_clause(clauses);
        self.score
    }

    /// Whether the document is admitted: no `MUST NOT` clause matched it,
    /// and either every `MUST` clause did, or — with no `MUST` clause in
    /// the query — any `SHOULD` did. With a `MUST` present the `SHOULD`
    /// clauses score but never admit.
    fn admitted(&self, must_total: usize) -> bool {
        !self.must_not
            && if must_total > 0 {
                self.musts == must_total
            } else {
                self.shoulds > 0
            }
    }
}

fn merge(
    scan: &mut Scan<'_, '_>,
    cursors: &mut [Cursor<'_>],
    window: &mut TopWindow,
    work: &mut crate::metrics::FulltextScanCounters,
) -> Result<()> {
    let clauses = scan.clauses;
    let must_total = clauses.iter().filter(|c| c.occur == Occur::Must).count();
    // The cursors on one document come out in cursor order, which is
    // query order.
    let mut frontier = Frontier::new(
        cursors
            .iter()
            .map(|cursor| cursor.head.map(|(doc, _)| doc))
            .collect(),
    );
    let kind = scan.detail.entity_kind();
    let mut at_doc: Vec<usize> = Vec::new();
    while let Some(doc) = frontier.take_next(&mut at_doc) {
        let mut fold = DocFold::new();
        for &at in &at_doc {
            let cursor = &mut cursors[at];
            let (_, addend) = cursor
                .head
                .expect("a cursor on the document carries its addend");
            fold.add(clauses, cursor.clause, cursor.field, addend);
            cursor.head = cursor.stream.next();
            frontier.put(at, cursor.head.map(|(next, _)| next));
        }
        work.postings_read += fold.clauses_matched;
        if !fold.admitted(must_total) {
            continue;
        }
        work.docs_scored += 1;
        let score = fold.finish(clauses);
        let id = scan.corpus.docs[doc as usize];
        // The lazy gate (ADR-0705, the vector scan's own): a row the
        // window would not keep never reads its properties.
        window.push_if_passes(score, id, || {
            entity_filters_pass(scan.graph, kind, id, scan.filters)
        })?;
    }
    Ok(())
}
