//! The layered predecessor-DAG search: a single-source BFS that keeps
//! shortest-path predecessors, trail enumeration over them, the shortest
//! closed trails through one node (ADR-0186, ADR-0189), and the
//! bidirectional all-shortest pair search (ADR-0601), which grows two such
//! DAGs with the same one layer step and joins them where they meet.

use std::collections::hash_map::Entry;

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, RelId, Result};

use crate::hash_seed::IdMap;
use crate::overlay::ExecGraph;
use crate::workspace::map_entries_bytes;

use super::{FrontierEdges, Search};

/// Summary of the shortest trails between two nodes without constructing any
/// trail: their common length (in relationships) and exact multiplicity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ShortestCount {
    pub(crate) depth: u32,
    pub(crate) count: u128,
}

/// Outcome of a trail-free shortest-path count query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountOutcome {
    /// No shortest path exists within the hop bounds.
    None,
    /// Shortest path(s) exist at `depth` with exact multiplicity `count`.
    Some(ShortestCount),
    /// The exact multiplicity exceeded `u128::MAX` (caller declines).
    Overflow,
}

/// A layered search's result: the shortest-path predecessors of every node
/// it reached.
pub(crate) struct Dag {
    origin: NodeId,
    /// Depth and first predecessor of each reached node other than the
    /// origin. The origin is never a member: a hop back to it is ignored
    /// at admission, so every entry carries a real first predecessor.
    first: IdMap<NodeId, (u32, (NodeId, RelId))>,
    /// Later same-depth predecessors; all-path searches only.
    more: IdMap<NodeId, Vec<(NodeId, RelId)>>,
}

/// One completed layer of a layered search, handed to the `on_layer`
/// consumer of [`Search::dag_layers`]: the nodes just reached, in discovery
/// order, over the search's settled predecessors. Its [`Layer::trails`]
/// reads only the reported nodes — a node's predecessors are final once its
/// layer completes, so a caller can read and emit the layer's trails at
/// once, before the deeper layers expand.
pub(crate) struct Layer<'a> {
    dag: &'a Dag,
    nodes: &'a [NodeId],
}

impl Layer<'_> {
    /// This layer's nodes, in discovery order.
    pub(crate) fn nodes(&self) -> &[NodeId] {
        self.nodes
    }

    /// Stream every trail the search holds from its origin to `target`,
    /// stopping immediately when `on_trail` returns `Ok(true)`. When
    /// `origin_first` is `true`, trails run `origin -> target`; when `false`,
    /// they run `target -> origin` directly from the predecessor walk without
    /// reversing. `target` must be one of this layer's nodes, whose
    /// predecessors are settled.
    pub(crate) fn for_each_trail(
        &self,
        graph: &ExecGraph<'_>,
        target: NodeId,
        origin_first: bool,
        on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        debug_assert!(
            self.nodes.contains(&target),
            "Layer::for_each_trail: {target} is not a node of this layer"
        );
        self.dag
            .for_each_trail_ordered(graph, target, origin_first, on_trail)
    }

    /// Shortest depth and multiplicity from the search's origin to `target`
    /// without constructing any trail. For a single-path search (`!all`),
    /// returns `count = 1` in O(1); for an all-path search (`all`), counts
    /// over the predecessor DAG using `memo` (amortized O(|V_dag| + |E_dag|)
    /// across the fan).
    pub(crate) fn count_and_depth(
        &self,
        graph: &ExecGraph<'_>,
        target: NodeId,
        all: bool,
        memo: &mut IdMap<NodeId, u128>,
        charge: &mut WorkspaceCharge,
    ) -> Result<CountOutcome> {
        debug_assert!(
            self.nodes.contains(&target),
            "Layer::count_and_depth: {target} is not a node of this layer"
        );
        let Some(depth) = self.dag.depth(target) else {
            return Ok(CountOutcome::None);
        };
        if !all {
            return Ok(CountOutcome::Some(ShortestCount { depth, count: 1 }));
        }
        match self.dag.count_ways(graph, target, memo, charge)? {
            Some(0) => Ok(CountOutcome::None),
            Some(count) => Ok(CountOutcome::Some(ShortestCount { depth, count })),
            None => Ok(CountOutcome::Overflow),
        }
    }
}

/// A layered search in progress: its DAG so far, the last layer it
/// completed (the next to expand) and that layer's depth.
struct Grown {
    dag: Dag,
    frontier: Vec<NodeId>,
    depth: u32,
    frontier_edges: FrontierEdges,
}

impl Grown {
    fn new(origin: NodeId) -> Self {
        Self {
            // Dense engine-id keys: the dense-id hasher rule (ADR-0355,
            // LABS-337), `hash_seed::IdMap`.
            dag: Dag {
                origin,
                first: IdMap::default(),
                more: IdMap::default(),
            },
            frontier: vec![origin],
            depth: 0,
            frontier_edges: FrontierEdges::default(),
        }
    }

    /// Total edge degree of the current frontier layer, cached until the next
    /// `grow` replaces it.
    fn layer_edges(&mut self, search: &Search<'_, '_>) -> usize {
        self.frontier_edges
            .get(|| search.frontier_edges(self.frontier.iter().copied()))
    }
}

impl Dag {
    /// Whether the search reached `node`: its origin or a node it keeps
    /// predecessors for.
    fn holds(&self, node: NodeId) -> bool {
        node == self.origin || self.first.contains_key(&node)
    }

    /// Shortest depth from `self.origin` to `node`, or `None` if unreached.
    pub(crate) fn depth(&self, node: NodeId) -> Option<u32> {
        if node == self.origin {
            Some(0)
        } else {
            self.first.get(&node).map(|&(d, _)| d)
        }
    }

    /// Count shortest trails from `self.origin` to `target` over the
    /// predecessor DAG without reconstructing any trail:
    /// `ways[origin] = 1`, `ways[v] = sum_{(u, _rid) in preds(v)} ways[u]`.
    ///
    /// Uses an explicit post-order stack (flat native stack) and memoizes
    /// per-node counts in `memo` (charged to `charge`), running in
    /// `O(|V_dag| + |E_dag|)` amortized across targets in the same DAG.
    /// Parallel edges between the same `(u, v)` pair occupy separate entries
    /// in `first`/`more` and each contributes `ways[u]`. Returns `Ok(None)`
    /// on `u128` overflow.
    pub(crate) fn count_ways(
        &self,
        graph: &ExecGraph<'_>,
        target: NodeId,
        memo: &mut IdMap<NodeId, u128>,
        charge: &mut WorkspaceCharge,
    ) -> Result<Option<u128>> {
        if target == self.origin {
            return Ok(Some(1));
        }
        if !self.first.contains_key(&target) {
            return Ok(Some(0));
        }
        if let Some(&ways) = memo.get(&target) {
            return Ok(Some(ways));
        }
        let mut stack: Vec<(NodeId, bool)> = vec![(target, false)];
        while let Some((node, ready)) = stack.pop() {
            graph.cancel_tick()?;
            if node == self.origin || memo.contains_key(&node) {
                continue;
            }
            let Some(&(_, (first_pred, _))) = self.first.get(&node) else {
                continue;
            };
            if !ready {
                stack.push((node, true));
                if first_pred != self.origin && !memo.contains_key(&first_pred) {
                    stack.push((first_pred, false));
                }
                if let Some(extras) = self.more.get(&node) {
                    for &(pred, _) in extras {
                        if pred != self.origin && !memo.contains_key(&pred) {
                            stack.push((pred, false));
                        }
                    }
                }
            } else {
                let mut sum: u128 = if first_pred == self.origin {
                    1
                } else {
                    *memo
                        .get(&first_pred)
                        .expect("post-order DFS computed predecessor before node")
                };
                if let Some(extras) = self.more.get(&node) {
                    for &(pred, _) in extras {
                        let w = if pred == self.origin {
                            1
                        } else {
                            *memo
                                .get(&pred)
                                .expect("post-order DFS computed predecessor before node")
                        };
                        match sum.checked_add(w) {
                            Some(next) => sum = next,
                            None => return Ok(None),
                        }
                    }
                }
                memo.insert(node, sum);
                if memo.len().is_power_of_two() {
                    charge.resize_with(|| map_entries_bytes(memo.len()))?;
                }
            }
        }
        charge.resize_with(|| map_entries_bytes(memo.len()))?;
        Ok(Some(
            *memo
                .get(&target)
                .expect("target was reached and computed above"),
        ))
    }

    /// Stream every trail the search holds from its origin to `target`,
    /// calling `on_trail` with a reusable slice in `origin -> target` order
    /// when `origin_first` is `true` or `target -> origin` order when `false`,
    /// and halting immediately when `on_trail` returns `Ok(true)`.
    ///
    /// Uses O(depth) scratch memory (an explicit DFS cursor stack plus one
    /// reusable trail buffer) and never materializes all trails at once
    /// (ADR-0555).
    pub(crate) fn for_each_trail_ordered(
        &self,
        graph: &ExecGraph<'_>,
        target: NodeId,
        origin_first: bool,
        mut on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        if !self.holds(target) {
            return Ok(false);
        }
        let Some(&(_, first_edge)) = self.first.get(&target) else {
            return on_trail(&[]);
        };
        struct Frame<'a> {
            first: (NodeId, RelId),
            more: &'a [(NodeId, RelId)],
            next_idx: usize,
        }
        let mut stack = vec![Frame {
            first: first_edge,
            more: self.more.get(&target).map(Vec::as_slice).unwrap_or(&[]),
            next_idx: 0,
        }];
        let mut rev_buf: Vec<RelId> = Vec::new();
        let mut fwd_buf: Vec<RelId> = Vec::new();

        while let Some(frame) = stack.last_mut() {
            let edge = if frame.next_idx == 0 {
                frame.next_idx = 1;
                Some(frame.first)
            } else {
                let more_idx = frame.next_idx - 1;
                if more_idx < frame.more.len() {
                    frame.next_idx += 1;
                    Some(frame.more[more_idx])
                } else {
                    None
                }
            };
            let Some((prev, rid)) = edge else {
                stack.pop();
                rev_buf.pop();
                continue;
            };
            graph.cancel_tick()?;
            rev_buf.push(rid);
            if let Some(&(_, prev_first)) = self.first.get(&prev) {
                stack.push(Frame {
                    first: prev_first,
                    more: self.more.get(&prev).map(Vec::as_slice).unwrap_or(&[]),
                    next_idx: 0,
                });
            } else {
                let halted = if origin_first {
                    fwd_buf.clear();
                    fwd_buf.extend(rev_buf.iter().rev().copied());
                    on_trail(&fwd_buf)?
                } else {
                    on_trail(&rev_buf)?
                };
                rev_buf.pop();
                if halted {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Every trail the search holds from its origin to `target`, origin
    /// first: all predecessor chains of an all-path search, the first chain
    /// otherwise. Empty when `target` was not reached.
    pub(crate) fn trails(&self, graph: &ExecGraph<'_>, target: NodeId) -> Result<Vec<Vec<RelId>>> {
        let mut out = Vec::new();
        self.for_each_trail_ordered(graph, target, true, |trail| {
            out.push(trail.to_vec());
            Ok(false)
        })?;
        Ok(out)
    }
}

impl Search<'_, '_> {
    /// Layered BFS from `origin`, at most `max` relationships deep and never
    /// over `skip`. Each node is expanded once, at its first depth; with
    /// `all`, later arrivals at that same depth are kept as extra
    /// predecessors. Arrivals back at `origin` are ignored, so every
    /// predecessor chain is a shortest path and hence a trail.
    ///
    /// `stop(node, depth)` sees each node as it is reached, the origin first
    /// at depth 0. After the first layer in which it returns true the search
    /// stops; one that keeps only first predecessors stops at once. A
    /// fallible stop (the end-pattern admission, whose property-map
    /// evaluation errors, LABS-668) aborts the search with its error.
    #[cfg(test)]
    pub(crate) fn dag(
        &self,
        origin: NodeId,
        stop: impl FnMut(NodeId, u32) -> Result<bool>,
    ) -> Result<Dag> {
        self.walk(origin, None, stop, |_| Ok(false))
    }

    /// [`Self::dag`] reporting each layer as it completes (ADR-0555): after
    /// the origin (depth 0, alone) and after every layer of newly reached
    /// nodes, `on_layer` gets that layer as a [`Layer`]. A node's
    /// predecessors are final once its layer completes (later arrivals are
    /// one layer deeper), so the layer's trails can be read and emitted at
    /// once; the deeper layers are never expanded when `on_layer` returns
    /// true, which is how a halted consumer stops the search itself. An
    /// empty layer is never reported: a search whose frontier empties simply
    /// ends.
    pub(crate) fn dag_layers(
        &self,
        origin: NodeId,
        on_layer: impl FnMut(Layer<'_>) -> Result<bool>,
    ) -> Result<Dag> {
        self.walk(origin, None, |_, _| Ok(false), on_layer)
    }

    /// The layered search's one body. [`Self::dag`] passes its per-node
    /// `stop` and a no-op layer channel; [`Self::dag_layers`] passes a no-op
    /// `stop` and its layer channel — each entry point carries exactly one
    /// stopping protocol.
    fn walk(
        &self,
        origin: NodeId,
        target: Option<NodeId>,
        mut stop: impl FnMut(NodeId, u32) -> Result<bool>,
        mut on_layer: impl FnMut(Layer<'_>) -> Result<bool>,
    ) -> Result<Dag> {
        let mut grown = Grown::new(origin);
        let mut stopped = stop(origin, 0)?;
        let mut halted = on_layer(Layer {
            dag: &grown.dag,
            nodes: &[origin],
        })?;
        while !stopped && !halted && grown.depth < self.max {
            stopped = self.grow(&mut grown, target, &mut stop)?;
            // The layer is complete (or, for a first-predecessor search
            // stopped inside it, final for every node it reached).
            // An empty layer reports nothing: the search simply ends.
            if grown.frontier.is_empty() {
                break;
            }
            halted = on_layer(Layer {
                dag: &grown.dag,
                nodes: &grown.frontier,
            })?;
        }
        Ok(grown.dag)
    }

    /// Expand `grown`'s frontier by one layer: each frontier node once,
    /// the layer it reaches becoming the new frontier. Returns whether
    /// `stop` fired on a node of the new layer; a first-predecessor search
    /// (`all` unset) ends the layer at that node. The one layer step,
    /// shared by [`Self::walk`] and the bidirectional
    /// [`Self::all_shortest_trails`].
    fn grow(
        &self,
        grown: &mut Grown,
        target: Option<NodeId>,
        stop: &mut impl FnMut(NodeId, u32) -> Result<bool>,
    ) -> Result<bool> {
        let origin = grown.dag.origin;
        let next_depth = grown.depth + 1;
        let mut next = Vec::new();
        let mut stopped = false;
        for &cur in &grown.frontier {
            // A non-origin frontier node reached during an open fan
            // (`target == None`) is reported in its layer as a potential
            // endpoint, but may only expand further if it is admitted as
            // an interior node.
            if grown.depth > 0 && !self.admits_interior(cur)? {
                continue;
            }
            self.each_hop(cur, |n, rid| {
                if Some(rid) == self.skip || n == origin {
                    return Ok(());
                }
                match grown.dag.first.entry(n) {
                    Entry::Vacant(v) => {
                        if target.is_some_and(|t| n != t) && !self.admits_interior(n)? {
                            return Ok(());
                        }
                        v.insert((next_depth, (cur, rid)));
                        next.push(n);
                        stopped |= stop(n, next_depth)?;
                    }
                    Entry::Occupied(o) if self.all && o.get().0 == next_depth => {
                        grown.dag.more.entry(n).or_default().push((cur, rid));
                    }
                    Entry::Occupied(_) => {}
                }
                Ok(())
            })?;
            if stopped && !self.all {
                break;
            }
        }
        grown.frontier = next;
        grown.depth = next_depth;
        grown.frontier_edges.clear();
        Ok(stopped)
    }

    /// Every shortest trail from `start` to `end` (distinct nodes) of at
    /// most `max` relationships, each start first: the same set the
    /// one-sided all-path `dag(start, |n, _| Ok(n == end))` search's
    /// [`Dag::trails`] holds, found by growing a layered DAG from both
    /// ends (ADR-0034's balanced rule, all-path form) so a distance-`d`
    /// pair expands two balls of radius about `d / 2` instead of one of
    /// radius `d`. The order of the trails is unspecified.
    ///
    /// The side with the smaller frontier grows one whole layer at a time.
    /// With no node common to both sides yet, the distance exceeds the
    /// sum of the two depths; so the first layer to contain a node the
    /// other side holds lands exactly on the shortest length, and the
    /// other side holds that node at its deepest layer. Every shortest
    /// trail crosses the grown layer at exactly one such node, so the
    /// trails are, per meeting node, the product of its start-side chains
    /// and end-side chains — disjoint across nodes, and each a shortest
    /// path, hence a trail.
    ///
    /// Precondition: `start` ≠ `end`, `min` ≤ 1, `all` set, no `skip`; a
    /// violating caller gets an internal error.
    /// Stream every shortest trail from `start` to `end` (distinct nodes)
    /// lazily from the bidirectional layered DAGs without materializing
    /// `heads`, `tails`, or their product `Vec<Vec<RelId>>` (ADR-0555).
    /// Stops immediately when `on_trail` returns `Ok(true)`.
    ///
    /// Precondition: `start` ≠ `end`, `min` ≤ 1, `all` set, no `skip`; a
    /// violating caller gets an internal error.
    pub(crate) fn for_each_all_shortest_trail(
        &self,
        start: NodeId,
        end: NodeId,
        on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        let Some((from_start, from_end, meets)) = self.all_shortest_meet(start, end)? else {
            return Ok(false);
        };
        self.stream_join_at(&from_start, &from_end, &meets, on_trail)
    }

    #[cfg(test)]
    pub(crate) fn all_shortest_trails(
        &self,
        start: NodeId,
        end: NodeId,
    ) -> Result<Vec<Vec<RelId>>> {
        let mut out = Vec::new();
        self.for_each_all_shortest_trail(start, end, |trail| {
            out.push(trail.to_vec());
            Ok(false)
        })?;
        Ok(out)
    }

    /// Count every shortest trail from `start` to `end` (distinct nodes) of at
    /// most `max` relationships without enumerating a single trail: runs the
    /// same bidirectional layered BFS as [`Self::all_shortest_trails`] and
    /// sums `ways_start[at] * ways_end[at]` across the meeting nodes in
    /// `O(|V_dag| + |E_dag|)`.
    pub(crate) fn all_shortest_count(&self, start: NodeId, end: NodeId) -> Result<CountOutcome> {
        let Some((from_start, from_end, meets)) = self.all_shortest_meet(start, end)? else {
            return Ok(CountOutcome::None);
        };
        let depth = from_start.depth + from_end.depth;
        let mut start_memo = IdMap::default();
        let mut end_memo = IdMap::default();
        let mut start_charge = WorkspaceCharge::empty();
        let mut end_charge = WorkspaceCharge::empty();
        let mut total: u128 = 0;
        for &at in &meets {
            debug_assert_eq!(
                from_start.dag.depth(at).unwrap_or(0) + from_end.dag.depth(at).unwrap_or(0),
                depth
            );
            let Some(heads) =
                from_start
                    .dag
                    .count_ways(self.graph, at, &mut start_memo, &mut start_charge)?
            else {
                return Ok(CountOutcome::Overflow);
            };
            let Some(tails) =
                from_end
                    .dag
                    .count_ways(self.graph, at, &mut end_memo, &mut end_charge)?
            else {
                return Ok(CountOutcome::Overflow);
            };
            let Some(prod) = heads.checked_mul(tails) else {
                return Ok(CountOutcome::Overflow);
            };
            let Some(sum) = total.checked_add(prod) else {
                return Ok(CountOutcome::Overflow);
            };
            total = sum;
        }
        if total == 0 {
            Ok(CountOutcome::None)
        } else {
            Ok(CountOutcome::Some(ShortestCount {
                depth,
                count: total,
            }))
        }
    }

    /// Shared bidirectional layered BFS meet for [`Self::all_shortest_trails`]
    /// and [`Self::all_shortest_count`].
    fn all_shortest_meet(
        &self,
        start: NodeId,
        end: NodeId,
    ) -> Result<Option<(Grown, Grown, Vec<NodeId>)>> {
        if start == end || self.min > 1 || !self.all || self.skip.is_some() {
            // A caller bug, not a data condition: past these the trails
            // would be silently wrong, so the precondition fails loudly in
            // release too.
            return Err(relate_core::Error::internal(
                "all_shortest_trails needs distinct ends, min_hops <= 1 and an all-path search",
            ));
        }
        let back = self.reversed();
        let mut from_start = Grown::new(start);
        let mut from_end = Grown::new(end);
        loop {
            if from_start.frontier.is_empty() || from_end.frontier.is_empty() {
                return Ok(None);
            }
            // The next layer's meet would make a trail this long.
            let next = u64::from(from_start.depth) + u64::from(from_end.depth) + 1;
            if next > u64::from(self.max) {
                return Ok(None);
            }
            let start_first = super::cheaper_frontier(
                (
                    from_start.layer_edges(self),
                    from_start.frontier.len(),
                    from_start.depth,
                ),
                (
                    from_end.layer_edges(&back),
                    from_end.frontier.len(),
                    from_end.depth,
                ),
            );
            let meets = if start_first {
                self.grow_to_meets(&mut from_start, &from_end)?
            } else {
                back.grow_to_meets(&mut from_end, &from_start)?
            };
            if !meets.is_empty() {
                return Ok(Some((from_start, from_end, meets)));
            }
        }
    }

    /// Grow `side` one all-path layer and return the new layer's nodes the
    /// `other` side already holds.
    fn grow_to_meets(&self, side: &mut Grown, other: &Grown) -> Result<Vec<NodeId>> {
        self.grow(side, Some(other.dag.origin), &mut |_, _| Ok(false))?;
        Ok(side
            .frontier
            .iter()
            .copied()
            .filter(|&n| other.dag.holds(n))
            .collect())
    }

    /// Stream the start-to-end trails through `meets` lazily: per node,
    /// every start-side chain (`start -> at`) joined with every end-side
    /// chain (`at -> end`) in one reusable `Vec<RelId>` buffer, stopping
    /// immediately when `on_trail` returns `Ok(true)` (ADR-0555).
    fn stream_join_at(
        &self,
        from_start: &Grown,
        from_end: &Grown,
        meets: &[NodeId],
        mut on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        let mut trail = Vec::with_capacity((from_start.depth + from_end.depth) as usize);
        for &at in meets {
            let halted = from_start
                .dag
                .for_each_trail_ordered(self.graph, at, true, |head| {
                    trail.clear();
                    trail.extend_from_slice(head);
                    let head_len = trail.len();
                    from_end
                        .dag
                        .for_each_trail_ordered(self.graph, at, false, |tail| {
                            trail.truncate(head_len);
                            trail.extend_from_slice(tail);
                            on_trail(&trail)
                        })
                })?;
            if halted {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The shortest closed trails through `s`, of length 1 to `max`: a first
    /// relationship `r` out of `s`, then a shortest way back to `s` that
    /// avoids `r`. A single first-arrival BFS from `s` would miss an
    /// undirected cycle that closes between two first-hop branches (a
    /// triangle) and could return over the relationship it left by
    /// (ADR-0186 Consequences). Once a length is found, later searches are
    /// capped at it (ties, with `self.all`) or below it.
    pub(crate) fn closed(&self, s: NodeId) -> Result<Vec<Vec<RelId>>> {
        let mut firsts = self.hops(s)?;
        // Self-loops first: no closed trail is shorter.
        firsts.sort_by_key(|&(x, _)| x != s);
        // The longest closed trail still wanted.
        let mut cap = self.max;
        let mut out: Vec<Vec<RelId>> = Vec::new();
        for (x, first) in firsts {
            if cap == 0 {
                break;
            }
            if x != s && !self.admits_interior(x)? {
                continue;
            }
            let back = Search {
                max: cap - 1,
                skip: Some(first),
                ..self.clone()
            };
            let rests = back
                .walk(x, Some(s), |n, _| Ok(n == s), |_| Ok(false))?
                .trails(self.graph, s)?;
            let Some(len) = rests.first().map(|rest| rest.len() + 1) else {
                continue;
            };
            if out.first().is_some_and(|t| t.len() > len) {
                out.clear();
            }
            out.extend(
                rests
                    .into_iter()
                    .map(|rest| std::iter::once(first).chain(rest).collect::<Vec<_>>()),
            );
            cap = if self.all { len as u32 } else { len as u32 - 1 };
        }
        Ok(out)
    }

    /// Count the shortest closed trails through `s` of length 1 to `max`
    /// without reconstructing any trail: mirrors [`Self::closed`], summing
    /// DAG ways back to `s` for each first hop at the minimum closed length.
    pub(crate) fn closed_count(&self, s: NodeId) -> Result<CountOutcome> {
        let mut firsts = self.hops(s)?;
        firsts.sort_by_key(|&(x, _)| x != s);
        let mut cap = self.max;
        let mut best_depth: Option<u32> = None;
        let mut total: u128 = 0;
        let mut memo = IdMap::default();
        let mut charge = WorkspaceCharge::empty();
        for (x, first) in firsts {
            if cap == 0 {
                break;
            }
            if x != s && !self.admits_interior(x)? {
                continue;
            }
            let back = Search {
                max: cap - 1,
                skip: Some(first),
                ..self.clone()
            };
            let dag = back.walk(x, Some(s), |n, _| Ok(n == s), |_| Ok(false))?;
            let Some(rest_depth) = dag.depth(s) else {
                continue;
            };
            let len = rest_depth + 1;
            let ways = if self.all {
                memo.clear();
                match dag.count_ways(self.graph, s, &mut memo, &mut charge)? {
                    Some(w) => w,
                    None => return Ok(CountOutcome::Overflow),
                }
            } else {
                1
            };
            if best_depth.is_some_and(|d| d > len) {
                best_depth = Some(len);
                total = 0;
            }
            if best_depth.is_none() || best_depth == Some(len) {
                best_depth = Some(len);
                match total.checked_add(ways) {
                    Some(sum) => total = sum,
                    None => return Ok(CountOutcome::Overflow),
                }
            }
            cap = if self.all { len } else { len - 1 };
        }
        match best_depth {
            Some(depth) if total > 0 => Ok(CountOutcome::Some(ShortestCount {
                depth,
                count: if self.all { total } else { 1 },
            })),
            _ => Ok(CountOutcome::None),
        }
    }
}
