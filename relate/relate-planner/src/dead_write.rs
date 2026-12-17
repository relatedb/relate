//! Statically dead data writes, for the `queryType` projection of the
//! access fold ([`crate::access`]).
//!
//! A `CREATE` / `SET` / `REMOVE` / `DELETE` whose input row stream is
//! provably empty runs on no rows, and Neo4j plans no write operator for
//! it: `MATCH (n) WHERE false CREATE (:Z)` reports `r`. [`DeadWrites`]
//! tracks, clause by clause through one part, whether the stream reaching
//! the next clause is provably empty. It is deliberately narrower than
//! "no row can reach this write": a write is called dead only in the
//! shapes below, so a statement that might write is never classified a
//! read.
//!
//! What empties the stream: a non-optional `MATCH`, a pass-through `WITH`
//! / `FILTER` or a `CALL … YIELD … WHERE` whose predicate folds to the
//! constant `false` ([`crate::literal::is_const_false`]). What keeps it empty: further
//! `MATCH`es, pass-through `WITH`s and dead writes. What ends the dead
//! run: any clause that can produce rows from nothing (`UNWIND`, `CALL`,
//! `CALL { … }`, `LOAD CSV`, a projecting `WITH` — renaming, computing,
//! aggregating, `DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT` — `MERGE`,
//! `FOREACH`), a `WITH` after an `OPTIONAL MATCH`, and any `MATCH` or
//! `WITH` after a dead write. `null`, `x OR false`, `LIMIT 0`,
//! `UNWIND []` and a parameter are not constant `false`.
//!
//! Only the `queryType` projection reads this. The namespace write gate
//! and the write route keep the conservative fold, so a dead write is
//! still gated and routed as a write, and read-only enforcement keys on
//! the executor's write-attempt fact, never on the query type.

use relate_ir::{Clause, Expr};

use crate::clause_kind::clause_is_droppable_data_write;
use crate::literal::is_const_false;

/// Whether an optional `WHERE` is the constant `false`.
fn filters_everything(predicate: Option<&Expr>) -> bool {
    predicate.is_some_and(is_const_false)
}

/// What is known about the row stream reaching the next clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    /// Rows may arrive.
    Live,
    /// Provably no rows.
    Dead,
    /// Provably no rows, and a dead write was passed: a later `MATCH` or
    /// `WITH` starts a live stream again.
    DeadAfterWrite,
}

impl Stream {
    /// The stream a `MATCH` or `WITH` sees: a dead write ends the dead run.
    fn restarted(self) -> Self {
        match self {
            Self::DeadAfterWrite => Self::Live,
            other => other,
        }
    }

    /// The stream after a filter: `emptied` when its predicate is constant
    /// `false`.
    fn filtered(self, emptied: bool) -> Self {
        if emptied {
            Self::Dead
        } else {
            self
        }
    }
}

/// The row-stream state of one part, advanced clause by clause. Disabled
/// ([`DeadWrites::disabled`]) it follows nothing and calls no write dead.
#[derive(Debug)]
pub(crate) struct DeadWrites {
    enabled: bool,
    stream: Stream,
    /// An `OPTIONAL MATCH` is in the current run, so a `WITH` after it
    /// never empties the stream.
    optional: bool,
}

impl DeadWrites {
    pub(crate) fn enabled() -> Self {
        Self {
            enabled: true,
            stream: Stream::Live,
            optional: false,
        }
    }

    /// Provably no rows from here on, as after `CALL … WHERE false`.
    fn dead() -> Self {
        Self {
            stream: Stream::Dead,
            ..Self::enabled()
        }
    }

    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::enabled()
        }
    }

    /// Advance past `clause`. `true` when it is a data write on a
    /// provably empty stream, so it contributes no write to the
    /// statement.
    pub(crate) fn step(&mut self, clause: &Clause) -> bool {
        if !self.enabled {
            return false;
        }
        if clause_is_droppable_data_write(clause) {
            let dead = self.stream != Stream::Live;
            if dead {
                self.stream = Stream::DeadAfterWrite;
                self.optional = false;
            }
            return dead;
        }
        match clause {
            Clause::Match {
                optional,
                where_clause,
                ..
            } => {
                self.stream = self.stream.restarted();
                if *optional {
                    self.optional = true;
                } else {
                    self.stream = self
                        .stream
                        .filtered(filters_everything(where_clause.as_ref()));
                }
            }
            Clause::With { .. } => match clause.pass_through_with() {
                Some(with) if !self.optional => {
                    self.stream = self
                        .stream
                        .restarted()
                        .filtered(filters_everything(with.where_clause));
                }
                _ => *self = Self::enabled(),
            },
            Clause::Call {
                optional: false,
                where_clause,
                ..
            } if filters_everything(where_clause.as_ref()) => {
                *self = Self::dead();
            }
            Clause::Return { .. } | Clause::Finish | Clause::Use { .. } => {}
            _ => *self = Self::enabled(),
        }
        false
    }
}
