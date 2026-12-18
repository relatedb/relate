//! Equality re-check walk across an examined candidate stream (ADR-0218, ADR-0063).
//!
//! Evaluates candidate nodes against the fixed predicate (labels and properties)
//! at a given snapshot timestamp, applying the read counter and optional cap.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use relate_core::{NodeId, Value};
use relate_names::{LabelId, PropKeyId};

use super::{visible_version, Graph};

pub(in crate::graph) type PropRecheck<'a> = (PropKeyId, &'a Value);

pub(in crate::graph) struct ResolvedRecheck<'a> {
    target: Option<(Vec<LabelId>, Vec<PropRecheck<'a>>)>,
    ts: u64,
    cap: Option<usize>,
}

impl<'a> ResolvedRecheck<'a> {
    pub(in crate::graph) fn walk<'g>(&self, graph: &'g Graph) -> RecheckWalk<'_, 'g> {
        let target = self
            .target
            .as_ref()
            .map(|(lids, kvs)| (lids.as_slice(), kvs.as_slice()));
        graph.recheck_walk(target, self.ts, self.cap)
    }
}

/// The fixed half of an equality re-check walk — what every examined
/// candidate is re-verified against, and the cap contract — bundled so
/// caller-driven re-checks read one context per candidate before resolving
/// into interned slices for [`RecheckWalk`].
pub(in crate::graph) struct RecheckSpec<'a> {
    /// Every pattern label and property, interned into slices and re-verified
    /// per candidate by [`Graph::raw_node_matches_kvs`].
    pub(in crate::graph) labels: &'a [String],
    pub(in crate::graph) props: &'a BTreeMap<String, Value>,
    /// The snapshot the re-check verifies against.
    pub(in crate::graph) ts: u64,
    /// The capped contract's stop: `Break` at the first `cap + 1`
    /// matches ([`Graph::lookup_nodes_upto_at`]); `None` never breaks.
    pub(in crate::graph) cap: Option<usize>,
}

impl<'a> RecheckSpec<'a> {
    /// Intern all labels and property keys against `graph`, fail-closed
    /// returning `None` if any label or property key was never interned.
    pub(in crate::graph) fn resolve(&self, graph: &Graph) -> ResolvedRecheck<'a> {
        let target = (|| {
            let lids = graph.intern_labels(self.labels)?;
            let kvs = self
                .props
                .iter()
                .map(|(k, v)| graph.interner.key_id(k).map(|kid| (kid, v)))
                .collect::<Option<Vec<_>>>()?;
            Some((lids, kvs))
        })();
        ResolvedRecheck {
            target,
            ts: self.ts,
            cap: self.cap,
        }
    }
}

/// One equality re-check walk over an id stream: the hits and the
/// examined count, carrying the shared per-candidate body (count the
/// read, re-verify the snapshot with the canonical node predicate,
/// record the hit, stop at the cap) and the closing count-and-sort.
/// The caller supplies only the stream — a label bucket, a declared
/// posting walk, or a lazy posting bucket — visiting each id through
/// [`Self::visit`] and taking the answer from [`Self::finish`].
pub(in crate::graph) struct RecheckWalk<'a, 'g> {
    graph: &'g Graph,
    target: Option<(&'a [LabelId], &'a [PropRecheck<'a>])>,
    ts: u64,
    cap: Option<usize>,
    matched: Vec<NodeId>,
    examined: u64,
}

impl RecheckWalk<'_, '_> {
    /// One examined candidate — the shared body; `Break` at the cap.
    pub(in crate::graph) fn visit(&mut self, id: NodeId) -> ControlFlow<()> {
        self.examined += 1;
        let hit = self
            .target
            .is_some_and(|(lids, kvs)| self.graph.raw_node_matches_kvs(id, lids, kvs, self.ts));
        if hit {
            self.matched.push(id);
        }
        if self.cap.is_some_and(|cap| self.matched.len() > cap) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// The closing half: count the reads, sort the hits.
    pub(in crate::graph) fn finish(self) -> Vec<NodeId> {
        crate::ctx::count_node_reads(self.examined);
        let mut matched = self.matched;
        matched.sort_unstable();
        matched.dedup();
        matched
    }
}

impl Graph {
    /// Begin one equality re-check walk over `target` slices at `ts` with `cap`.
    pub(in crate::graph) fn recheck_walk<'a>(
        &self,
        target: Option<(&'a [LabelId], &'a [PropRecheck<'a>])>,
        ts: u64,
        cap: Option<usize>,
    ) -> RecheckWalk<'a, '_> {
        RecheckWalk {
            graph: self,
            target,
            ts,
            cap,
            matched: Vec::new(),
            examined: 0,
        }
    }

    /// Raw-version per-candidate re-check against multiple properties: true when
    /// `id` has a visible version at `ts` carrying every label in `lids` and every
    /// property in `kvs` passing `have.eq_non_null(v)`.
    pub(in crate::graph) fn raw_node_matches_kvs(
        &self,
        id: NodeId,
        lids: &[LabelId],
        kvs: &[(PropKeyId, &Value)],
        ts: u64,
    ) -> bool {
        self.nodes.get(&id).is_some_and(|vers| {
            visible_version(&vers, ts).is_some_and(|ver| {
                ver.live.has_labels(&self.interner, lids)
                    && kvs.iter().all(|(kid, v)| {
                        ver.live
                            .props
                            .view()
                            .get(*kid)
                            .is_some_and(|have| have.to_owned().eq_non_null(v))
                    })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn recheck_walk_matches_node_matches_identically() {
        let g = Graph::default();
        g.begin_write().unwrap();
        // Matching node
        let n_match = g
            .create_node(
                vec!["A".into(), "B".into()],
                BTreeMap::from([
                    ("num".into(), Value::Int(1)),
                    ("name".into(), Value::String("alice".into())),
                    ("extra".into(), Value::Int(99)),
                ]),
            )
            .unwrap();
        // Matching node with float 1.0 (numeric equivalence: 1 == 1.0)
        let n_float = g
            .create_node(
                vec!["A".into(), "B".into()],
                BTreeMap::from([
                    ("num".into(), Value::Float(1.0)),
                    ("name".into(), Value::String("alice".into())),
                ]),
            )
            .unwrap();
        // Missing label ("B")
        let n_miss_label = g
            .create_node(
                vec!["A".into()],
                BTreeMap::from([
                    ("num".into(), Value::Int(1)),
                    ("name".into(), Value::String("alice".into())),
                ]),
            )
            .unwrap();
        // Missing property ("name")
        let n_miss_prop = g
            .create_node(
                vec!["A".into(), "B".into()],
                BTreeMap::from([("num".into(), Value::Int(1))]),
            )
            .unwrap();
        // Non-matching property value
        let n_wrong_val = g
            .create_node(
                vec!["A".into(), "B".into()],
                BTreeMap::from([
                    ("num".into(), Value::Int(2)),
                    ("name".into(), Value::String("alice".into())),
                ]),
            )
            .unwrap();
        // Deleted node
        let n_deleted = g
            .create_node(
                vec!["A".into(), "B".into()],
                BTreeMap::from([
                    ("num".into(), Value::Int(1)),
                    ("name".into(), Value::String("alice".into())),
                ]),
            )
            .unwrap();
        g.commit_write();

        g.begin_write().unwrap();
        g.delete_node(n_deleted, true).unwrap();
        g.commit_write();

        let ts = g.commit_ts();
        let all_candidates = vec![
            n_match,
            n_float,
            n_miss_label,
            n_miss_prop,
            n_wrong_val,
            n_deleted,
        ];

        let test_cases: Vec<(Vec<String>, BTreeMap<String, Value>)> = vec![
            (
                vec!["A".into(), "B".into()],
                BTreeMap::from([
                    ("num".into(), Value::Int(1)),
                    ("name".into(), Value::String("alice".into())),
                ]),
            ),
            // Pattern has label never interned in graph
            (
                vec!["UnknownLabel".into()],
                BTreeMap::from([("num".into(), Value::Int(1))]),
            ),
            // Pattern has property key never interned in graph
            (
                vec!["A".into()],
                BTreeMap::from([("unknown_key".into(), Value::Int(1))]),
            ),
            // Empty labels and empty properties (matches all live nodes)
            (vec![], BTreeMap::new()),
            // Only labels
            (vec!["A".into()], BTreeMap::new()),
            // Only properties
            (
                vec![],
                BTreeMap::from([("name".into(), Value::String("alice".into()))]),
            ),
            // Property with Null sought (should match nothing since null is never eq_non_null)
            (
                vec!["A".into()],
                BTreeMap::from([("num".into(), Value::Null)]),
            ),
        ];

        for (labels, props) in test_cases {
            let spec = RecheckSpec {
                labels: &labels,
                props: &props,
                ts,
                cap: None,
            };
            let resolved = spec.resolve(&g);
            let mut walk = resolved.walk(&g);
            for &id in &all_candidates {
                let _ = walk.visit(id);
            }
            let walk_hits = walk.finish();

            let mut eager_hits = Vec::new();
            for &id in &all_candidates {
                if let Some(n) = g.node_at(id, ts) {
                    if Graph::node_matches(&n, &labels, &props) {
                        eager_hits.push(id);
                    }
                }
            }
            eager_hits.sort_unstable();

            assert_eq!(
                walk_hits, eager_hits,
                "recheck_walk mismatch for labels={labels:?}, props={props:?}"
            );
        }
    }
}
