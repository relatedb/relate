//! Cyclic pattern-graph decomposition and greedy vertex ordering for
//! Worst-Case Optimal Join (WCOJ) multi-way CSR `Intersect` (ADR-0749).
//!
//! Shared between `relate-planner` (`MatchStrategy::WcojIntersect` selection
//! and `EXPLAIN`) and `relate-executor` (`exec/join/intersect.rs`) so planning
//! and execution agree on eligibility and variable elimination order.

use std::collections::{HashMap, HashSet, VecDeque};

use relate_ir::{path_pattern_vars, Clause, Direction, Expr, MatchMode, PathPattern, RelPattern};
use relate_names::{NamedToken, SmallName};

use crate::stats::PatternStats;

use super::estimate::{endpoint_estimate, where_conjuncts_of};
use super::seed_rows;

/// Reference to one relationship pattern inside a `MATCH` clause's `patterns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojEdgeRef {
    pub pat_idx: usize,
    pub rel_idx: usize,
    pub variable: Option<SmallName>,
    /// Per-clause edge uniqueness group (`Some(group_id)` when the owning
    /// `MATCH` clause has `MatchMode::DifferentRelationships` and `>= 2`
    /// total edges; `None` for `RepeatableElements` or singleton-edge clauses).
    pub uniqueness_group: Option<u16>,
}

/// One backward edge from an already-bound vertex (`from_level < current`)
/// to the vertex being closed at `current`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojBackEdge {
    pub from_level: usize,
    /// Direction to traverse from the bound vertex (`from_level`) to the closing vertex.
    pub dir_from_bound: Direction,
    pub edge: WcojEdgeRef,
}

/// One vertex in the WCOJ variable elimination order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojVertexPlan {
    pub variable: Option<SmallName>,
    /// All `(pat_idx, node_idx)` occurrences of this vertex across `patterns`.
    pub occurrences: Vec<(usize, usize)>,
    /// Edges connecting already-bound vertices (`< level`) to this vertex.
    pub backward_edges: Vec<WcojBackEdge>,
    /// Self-loop edges where both endpoints are this vertex.
    pub self_loops: Vec<WcojEdgeRef>,
}

/// Planned WCOJ vertex elimination order for a cyclic fixed-length `MATCH` clause
/// or a fused prefix of consecutive plain `MATCH` clauses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojPlan {
    pub vertices: Vec<WcojVertexPlan>,
    pub edge_count: usize,
}

/// Maximal fused prefix of consecutive plain `MATCH` clauses admitted by WCOJ,
/// flattened into one pattern list with per-pattern edge uniqueness groups.
#[derive(Debug)]
pub struct FusedWcojRun<'a> {
    /// Number of consecutive `MATCH` clauses fused (`>= 1`).
    pub clause_count: usize,
    /// Flattened `PathPattern` references in clause order.
    pub patterns: Vec<&'a PathPattern>,
    /// Per-pattern edge uniqueness group matching `patterns[i]`.
    pub pattern_groups: Vec<Option<u16>>,
    /// Non-`None` clause-level `WHERE` expressions in clause order.
    pub where_clauses: Vec<&'a Expr>,
}

struct RawEdge {
    src: usize,
    dst: usize,
    dir: Direction,
    edge: WcojEdgeRef,
}

/// Scan the maximal contiguous prefix of plain `MATCH` clauses (`optional: false`,
/// `search: None`) starting at `clauses[0]`, and return the longest prefix
/// `1..=run_len` that decomposes into a valid connected cyclic [`WcojPlan`].
///
/// Maximum number of consecutive plain `MATCH` clauses considered for a single
/// fused WCOJ run. Bounds worst-case prefix-shrinking planning work to
/// `O(MAX_FUSED_MATCH_CLAUSES^2)` while comfortably covering multi-`MATCH`
/// cyclic queries (e.g. 7–10 clause star/triangle/cycle shapes).
pub const MAX_FUSED_MATCH_CLAUSES: usize = 16;

/// Scan the maximal contiguous prefix of plain `MATCH` clauses (up to
/// [`MAX_FUSED_MATCH_CLAUSES`]) and find the longest prefix (`k` from
/// `run_len` down to `1`) that compiles to a valid connected cyclic [`WcojPlan`].
///
/// Each clause's `MatchMode::DifferentRelationships` edge uniqueness is encoded
/// via `uniqueness_group`:
/// - `None` if `MatchMode::RepeatableElements` OR the clause has `<= 1` total
///   edges across its patterns (singleton group — edge uniqueness is vacuously true).
/// - `Some(clause_idx as u16)` if `MatchMode::DifferentRelationships` and the
///   clause has `>= 2` total edges.
pub fn collect_fused_wcoj_run<'a>(
    clauses: &'a [Clause],
    bound: &HashSet<String>,
    stats: &dyn PatternStats,
) -> Option<(FusedWcojRun<'a>, WcojPlan)> {
    let run_len = clauses
        .iter()
        .take(MAX_FUSED_MATCH_CLAUSES)
        .take_while(|c| {
            matches!(
                c,
                Clause::Match {
                    optional: false,
                    search: None,
                    ..
                }
            )
        })
        .count();
    if run_len == 0 {
        return None;
    }

    for k in (1..=run_len).rev() {
        let mut patterns: Vec<&'a PathPattern> = Vec::new();
        let mut pattern_groups: Vec<Option<u16>> = Vec::new();
        let mut where_clauses: Vec<&'a Expr> = Vec::new();
        let mut overflow = false;

        for (clause_idx, clause) in clauses[..k].iter().enumerate() {
            let Clause::Match {
                match_mode,
                patterns: clause_pats,
                where_clause,
                ..
            } = clause
            else {
                unreachable!("run_len only spans plain MATCH clauses");
            };
            let clause_edges: usize = clause_pats.iter().map(|p| p.rels.len()).sum();
            let group = match match_mode {
                MatchMode::RepeatableElements => None,
                MatchMode::DifferentRelationships if clause_edges <= 1 => None,
                MatchMode::DifferentRelationships => {
                    let Ok(gid) = u16::try_from(clause_idx) else {
                        overflow = true;
                        break;
                    };
                    Some(gid)
                }
            };
            for p in clause_pats {
                patterns.push(p);
                pattern_groups.push(group);
            }
            if let Some(w) = where_clause {
                where_clauses.push(w);
            }
        }
        if overflow {
            continue;
        }

        if let Some(plan) =
            plan_wcoj_fused(&patterns, &pattern_groups, &where_clauses, bound, stats)
        {
            return Some((
                FusedWcojRun {
                    clause_count: k,
                    patterns,
                    pattern_groups,
                    where_clauses,
                },
                plan,
            ));
        }
    }

    None
}

/// Decompose a single `MATCH` clause into a [`WcojPlan`] if it is an eligible
/// connected cyclic fixed-length pattern with at least one vertex closing
/// `>= 2` distinct already-bound neighbors.
pub fn plan_wcoj(
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    bound: &HashSet<String>,
    stats: &dyn PatternStats,
) -> Option<WcojPlan> {
    let pat_refs: Vec<&PathPattern> = patterns.iter().collect();
    let total_edges: usize = patterns.iter().map(|p| p.rels.len()).sum();
    let group = (total_edges >= 2).then_some(0u16);
    let groups = vec![group; patterns.len()];
    let wheres: Vec<&Expr> = where_clause.into_iter().collect();
    plan_wcoj_fused(&pat_refs, &groups, &wheres, bound, stats)
}

/// Decompose a flattened slice of patterns (from one or more consecutive plain
/// `MATCH` clauses) with per-pattern edge uniqueness groups and clause-level
/// `WHERE` predicates into a [`WcojPlan`].
pub fn plan_wcoj_fused(
    patterns: &[&PathPattern],
    pattern_groups: &[Option<u16>],
    where_clauses: &[&Expr],
    bound: &HashSet<String>,
    stats: &dyn PatternStats,
) -> Option<WcojPlan> {
    if patterns.is_empty() || patterns.len() != pattern_groups.len() {
        return None;
    }

    let mut pat_vars: HashSet<String> = HashSet::new();
    let mut seen_rel_vars: HashSet<&SmallName> = HashSet::new();

    for &p in patterns {
        if p.nodes.is_empty()
            || p.rels.len() != p.nodes.len() - 1
            || p.is_shortest_path_function
            || p.has_path_name()
            || p.mode.is_some()
            || p.selector.is_some()
            || p.where_clause.is_some()
            || !p.has_compact_alternating_elements()
        {
            return None;
        }
        for n in &p.nodes {
            if !n.has_static_labels() {
                return None;
            }
            if let Some(props) = &n.properties {
                if !matches!(props, Expr::Map(_)) {
                    return None;
                }
            }
        }
        for r in &p.rels {
            if r.var_length
                || r.quantified
                || !r.types_are_complete_filter()
                || r.properties.is_some()
                || r.where_clause.is_some()
                || r.min_hops != 1
                || r.max_hops.is_some_and(|max| max != 1)
            {
                return None;
            }
            if let Some(rv) = &r.variable {
                if !seen_rel_vars.insert(rv) {
                    return None;
                }
            }
        }
        for v in path_pattern_vars(p) {
            if v.with_str(|s| bound.contains(s)) {
                return None;
            }
            pat_vars.insert(v.to_string());
        }
    }

    for &p in patterns {
        for n in &p.nodes {
            if let Some(props) = &n.properties {
                if !relate_ir::all_vars_satisfy(props, |v| pat_vars.contains(v)) {
                    return None;
                }
            }
            if let Some(w) = &n.where_clause {
                if !relate_ir::all_vars_satisfy(w, |v| pat_vars.contains(v)) {
                    return None;
                }
            }
        }
    }

    for &w in where_clauses {
        if !relate_ir::all_vars_satisfy(w, |v| pat_vars.contains(v)) {
            return None;
        }
    }

    // Build pattern graph (V, E), merging named node occurrences by variable name.
    let mut name_to_vid: HashMap<&SmallName, usize> = HashMap::new();
    let mut vertex_vars: Vec<Option<SmallName>> = Vec::new();
    let mut vertex_occs: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut raw_edges: Vec<RawEdge> = Vec::new();

    for (pat_idx, &p) in patterns.iter().enumerate() {
        let uniqueness_group = pattern_groups[pat_idx];
        let mut node_vids: Vec<usize> = Vec::with_capacity(p.nodes.len());
        for (node_idx, n) in p.nodes.iter().enumerate() {
            let vid = if let Some(var) = &n.variable {
                if let Some(&existing) = name_to_vid.get(var) {
                    existing
                } else {
                    let id = vertex_vars.len();
                    name_to_vid.insert(var, id);
                    vertex_vars.push(Some(var.clone()));
                    vertex_occs.push(Vec::new());
                    id
                }
            } else {
                let id = vertex_vars.len();
                vertex_vars.push(None);
                vertex_occs.push(Vec::new());
                id
            };
            vertex_occs[vid].push((pat_idx, node_idx));
            node_vids.push(vid);
        }

        for (rel_idx, r) in p.rels.iter().enumerate() {
            raw_edges.push(RawEdge {
                src: node_vids[rel_idx],
                dst: node_vids[rel_idx + 1],
                dir: r.direction,
                edge: WcojEdgeRef {
                    pat_idx,
                    rel_idx,
                    variable: r.variable.clone(),
                    uniqueness_group,
                },
            });
        }
    }

    let n_verts = vertex_vars.len();
    if n_verts < 3 || raw_edges.len() < 3 {
        return None;
    }

    // Build undirected adjacency list for connectivity and degree checks.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_verts];
    for e in &raw_edges {
        if e.src != e.dst {
            adj[e.src].push(e.dst);
            adj[e.dst].push(e.src);
        }
    }

    // Require a single connected component.
    if !is_connected(n_verts, &adj) {
        return None;
    }

    // Estimate each vertex's cardinality using its most selective occurrence.
    let mut conjuncts: Vec<&Expr> = Vec::new();
    for &w in where_clauses {
        conjuncts.extend(where_conjuncts_of(Some(w)));
    }
    let unbound = |_: &str| false;
    let vertex_est: Vec<u128> = (0..n_verts)
        .map(|vid| {
            vertex_occs[vid]
                .iter()
                .map(|&(pi, ni)| {
                    let est = endpoint_estimate(
                        &patterns[pi].nodes[ni],
                        &unbound,
                        conjuncts.iter().copied(),
                        stats,
                    );
                    seed_rows(est)
                })
                .min()
                .unwrap_or(u128::MAX)
        })
        .collect();

    // Cost-based directed-fanout multi-start WCOJ vertex elimination order:
    // evaluate a greedy elimination order from each candidate start vertex
    // using directed edge fanouts and cumulative probe work, keeping the
    // order with minimum total work.
    let (order, level_of) = choose_vertex_order(
        n_verts,
        patterns,
        &raw_edges,
        &adj,
        &vertex_est,
        &vertex_occs,
        stats,
    )?;

    // Build WcojVertexPlan per level and check that at least one vertex closes
    // >= 2 distinct already-bound neighbors.
    let mut vertices: Vec<WcojVertexPlan> = order
        .iter()
        .map(|&vid| WcojVertexPlan {
            variable: vertex_vars[vid].clone(),
            occurrences: std::mem::take(&mut vertex_occs[vid]),
            backward_edges: Vec::new(),
            self_loops: Vec::new(),
        })
        .collect();

    for e in &raw_edges {
        let l_src = level_of[e.src]?;
        let l_dst = level_of[e.dst]?;
        if l_src == l_dst {
            vertices[l_src].self_loops.push(e.edge.clone());
        } else if l_src < l_dst {
            vertices[l_dst].backward_edges.push(WcojBackEdge {
                from_level: l_src,
                dir_from_bound: e.dir,
                edge: e.edge.clone(),
            });
        } else {
            vertices[l_src].backward_edges.push(WcojBackEdge {
                from_level: l_dst,
                dir_from_bound: e.dir.flip(),
                edge: e.edge.clone(),
            });
        }
    }

    let has_multi_way_close = vertices.iter().any(|vp| {
        let distinct_neighbors: HashSet<usize> =
            vp.backward_edges.iter().map(|b| b.from_level).collect();
        distinct_neighbors.len() >= 2
    });
    if !has_multi_way_close {
        return None;
    }

    Some(WcojPlan {
        vertices,
        edge_count: raw_edges.len(),
    })
}

fn is_connected(n_verts: usize, adj: &[Vec<usize>]) -> bool {
    let mut visited = vec![false; n_verts];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0);
    let mut seen = 1usize;
    while let Some(u) = queue.pop_front() {
        for &w in &adj[u] {
            if !visited[w] {
                visited[w] = true;
                seen += 1;
                queue.push_back(w);
            }
        }
    }
    seen == n_verts
}

/// Conservative selectivity floor for multi-way CSR intersection when
/// estimating output cardinality from `k >= 2` backward edges. Prevents
/// correlated edges from over-discounting high-fanout prefixes.
const CONSERVATIVE_INTERSECT_FLOOR: f64 = 0.05;

/// Positive lower bound on simulated `cur_rows` so selectivity comparisons
/// remain meaningful without collapsing to zero.
const MIN_SIMULATED_ROWS: f64 = 1e-3;

/// Fallback directed fanout when `PatternStats` provides neither degree
/// moments/in-degree sums nor relationship-type counts (e.g. `NoPatternStats`
/// or unlabeled endpoints).
const DEFAULT_EDGE_FANOUT: f64 = 1.0;

/// Maximum vertex count for exact Selinger-style connected-subset DP (`2^10 = 1024`
/// states). Larger cyclic patterns fall back to multi-start greedy using the
/// exact same [`step_cost`] model.
const EXACT_DP_MAX_VERTS: usize = 10;

/// Total-ordered `f64` wrapper using `f64::total_cmp` for deterministic,
/// panic-free tuple comparisons.
#[derive(Clone, Copy, Debug)]
struct OrderedF64(f64);

impl PartialEq for OrderedF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

struct OrderCandidate {
    order: Vec<usize>,
    level_of: Vec<Option<usize>>,
    total_work: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct StepKey {
    out_factor: OrderedF64,
    probe_work: OrderedF64,
    back_count: std::cmp::Reverse<usize>,
    vertex_est: u128,
    degree: std::cmp::Reverse<usize>,
    vid: usize,
}

struct StepChoice {
    key: StepKey,
    vid: usize,
    out_factor: f64,
    probe_work: f64,
}

struct StepCost {
    back_count: usize,
    out_factor: f64,
    probe_work: f64,
    next_rows: f64,
}

#[derive(Clone, Copy)]
struct DpState {
    total_work: f64,
    cur_rows: f64,
    order: [u8; EXACT_DP_MAX_VERTS],
    len: u8,
}

fn collect_vertex_labels(
    patterns: &[&PathPattern],
    vertex_occs: &[Vec<(usize, usize)>],
) -> Vec<Vec<NamedToken>> {
    vertex_occs
        .iter()
        .map(|occs| {
            let mut labels: Vec<NamedToken> = Vec::new();
            for &(pi, ni) in occs {
                for label in &patterns[pi].nodes[ni].labels {
                    if !labels.iter().any(|existing| existing.0 == label.0) {
                        labels.push(label.clone());
                    }
                }
            }
            labels
        })
        .collect()
}

/// Average number of neighbors reached from one bound `from_vid` node along
/// `(rel, dir_from_bound)` using `PatternStats`.
///
/// Primary source: `PatternStats::degree_moments` (outgoing) and
/// `PatternStats::in_degree_sum` (incoming) divided by `from_vid`'s unfiltered
/// label population. Secondary fallback (for stats without histograms or pair
/// counts): sum of `PatternStats::rel_type_rows` (doubled for `Direction::Both`)
/// divided by `from_vid`'s label population. Falls back to [`DEFAULT_EDGE_FANOUT`]
/// when stats or endpoint population are unavailable.
fn directed_edge_fanout(
    from_labels: &[NamedToken],
    from_pop: Option<u64>,
    rel: &RelPattern,
    dir_from_bound: Direction,
    stats: &dyn PatternStats,
) -> f64 {
    let Some(pop) = from_pop else {
        return DEFAULT_EDGE_FANOUT;
    };
    if pop == 0 {
        return 0.0;
    }

    let primary_sum = match dir_from_bound {
        Direction::Outgoing => stats.degree_moments(from_labels, &rel.types).map(|m| m.sum),
        Direction::Incoming => stats.in_degree_sum(from_labels, &rel.types),
        Direction::Both => stats
            .degree_moments(from_labels, &rel.types)
            .zip(stats.in_degree_sum(from_labels, &rel.types))
            .map(|(m, inbound)| m.sum.saturating_add(inbound)),
    };

    let directed_sum = primary_sum.or_else(|| {
        if rel.types.is_empty() {
            return None;
        }
        let mut total = 0u128;
        for rel_type in &rel.types {
            total = total.saturating_add(u128::from(stats.rel_type_rows(rel_type)?));
        }
        Some(match dir_from_bound {
            Direction::Both => total.saturating_mul(2),
            Direction::Outgoing | Direction::Incoming => total,
        })
    });

    match directed_sum {
        Some(sum) => {
            let fanout = sum as f64 / pop as f64;
            if fanout.is_finite() && fanout >= 0.0 {
                fanout
            } else {
                DEFAULT_EDGE_FANOUT
            }
        }
        None => DEFAULT_EDGE_FANOUT,
    }
}

/// Compute the WCOJ step cost of closing unplaced vertex `v` given the
/// already-placed predicate `is_placed` and current simulated row count
/// `cur_rows`. Returns `None` when `v` has no backward edge to any placed vertex.
#[allow(clippy::too_many_arguments)]
fn step_cost(
    v: usize,
    cur_rows: f64,
    is_placed: impl Fn(usize) -> bool,
    patterns: &[&PathPattern],
    raw_edges: &[RawEdge],
    vertex_est: &[u128],
    vertex_labels: &[Vec<NamedToken>],
    vertex_label_pop: &[Option<u64>],
    stats: &dyn PatternStats,
    back_fanouts: &mut Vec<f64>,
) -> Option<StepCost> {
    back_fanouts.clear();
    for e in raw_edges {
        let (from_vid, dir_from_bound) = if e.src == v && e.dst != v && is_placed(e.dst) {
            (e.dst, e.dir.flip())
        } else if e.dst == v && e.src != v && is_placed(e.src) {
            (e.src, e.dir)
        } else {
            continue;
        };
        let rel = &patterns[e.edge.pat_idx].rels[e.edge.rel_idx];
        back_fanouts.push(directed_edge_fanout(
            &vertex_labels[from_vid],
            vertex_label_pop[from_vid],
            rel,
            dir_from_bound,
            stats,
        ));
    }
    let back_count = back_fanouts.len();
    if back_count == 0 {
        return None;
    }

    let (argmin_idx, &min_d) = back_fanouts
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| a.total_cmp(b))?;

    let v_est = vertex_est[v] as f64;
    let v_denom = v_est.max(1.0);
    let mut out_factor = min_d.min(v_est);
    for (j, &dj) in back_fanouts.iter().enumerate() {
        if j != argmin_idx {
            out_factor *= (dj / v_denom).clamp(CONSERVATIVE_INTERSECT_FLOOR, 1.0);
        }
    }
    let probe_work = cur_rows * min_d;
    let next_rows = (cur_rows * out_factor).max(MIN_SIMULATED_ROWS);

    Some(StepCost {
        back_count,
        out_factor,
        probe_work,
        next_rows,
    })
}

fn dp_state_better(
    cand: &DpState,
    best: &DpState,
    vertex_est: &[u128],
    adj: &[Vec<usize>],
) -> bool {
    match cand.total_work.total_cmp(&best.total_work) {
        std::cmp::Ordering::Less => return true,
        std::cmp::Ordering::Greater => return false,
        std::cmp::Ordering::Equal => {}
    }
    match cand.cur_rows.total_cmp(&best.cur_rows) {
        std::cmp::Ordering::Less => return true,
        std::cmp::Ordering::Greater => return false,
        std::cmp::Ordering::Equal => {}
    }
    let len = usize::from(cand.len);
    for i in 0..len {
        let cv = usize::from(cand.order[i]);
        let bv = usize::from(best.order[i]);
        let ckey = (vertex_est[cv], std::cmp::Reverse(adj[cv].len()), cv);
        let bkey = (vertex_est[bv], std::cmp::Reverse(adj[bv].len()), bv);
        match ckey.cmp(&bkey) {
            std::cmp::Ordering::Less => return true,
            std::cmp::Ordering::Greater => return false,
            std::cmp::Ordering::Equal => {}
        }
    }
    false
}

/// Exact Selinger-style connected-subset DP over `dp[mask]` for
/// `n_verts <= EXACT_DP_MAX_VERTS`. Iterates masks in ascending integer order,
/// which is a valid topological order of subset inclusion (`mask | (1 << v) > mask`).
#[allow(clippy::too_many_arguments)]
fn exact_subset_dp_order(
    n_verts: usize,
    patterns: &[&PathPattern],
    raw_edges: &[RawEdge],
    adj: &[Vec<usize>],
    vertex_est: &[u128],
    vertex_labels: &[Vec<NamedToken>],
    vertex_label_pop: &[Option<u64>],
    stats: &dyn PatternStats,
) -> Option<(Vec<usize>, Vec<Option<usize>>)> {
    let full_mask = (1usize << n_verts) - 1;
    let mut dp: Vec<Option<DpState>> = vec![None; 1usize << n_verts];

    for v in 0..n_verts {
        let start_rows = vertex_est[v] as f64;
        let mut order = [0u8; EXACT_DP_MAX_VERTS];
        order[0] = v as u8;
        dp[1usize << v] = Some(DpState {
            total_work: start_rows,
            cur_rows: start_rows.max(MIN_SIMULATED_ROWS),
            order,
            len: 1,
        });
    }

    let mut back_fanouts: Vec<f64> = Vec::new();

    for mask in 1..full_mask {
        let Some(state) = dp[mask] else {
            continue;
        };
        let next_len = usize::from(state.len);
        for v in 0..n_verts {
            if (mask & (1usize << v)) != 0 {
                continue;
            }
            let Some(step) = step_cost(
                v,
                state.cur_rows,
                |u| (mask & (1usize << u)) != 0,
                patterns,
                raw_edges,
                vertex_est,
                vertex_labels,
                vertex_label_pop,
                stats,
                &mut back_fanouts,
            ) else {
                continue;
            };
            let mut next_order = state.order;
            next_order[next_len] = v as u8;
            let cand = DpState {
                total_work: state.total_work + step.probe_work,
                cur_rows: step.next_rows,
                order: next_order,
                len: (next_len + 1) as u8,
            };
            let next_mask = mask | (1usize << v);
            let replace = dp[next_mask]
                .as_ref()
                .is_none_or(|best| dp_state_better(&cand, best, vertex_est, adj));
            if replace {
                dp[next_mask] = Some(cand);
            }
        }
    }

    let best = dp[full_mask]?;
    let order: Vec<usize> = best.order[..n_verts]
        .iter()
        .map(|&v| usize::from(v))
        .collect();
    let mut level_of: Vec<Option<usize>> = vec![None; n_verts];
    for (lvl, &vid) in order.iter().enumerate() {
        level_of[vid] = Some(lvl);
    }
    Some((order, level_of))
}

#[allow(clippy::too_many_arguments)]
fn greedy_order_from(
    start_vid: usize,
    n_verts: usize,
    patterns: &[&PathPattern],
    raw_edges: &[RawEdge],
    adj: &[Vec<usize>],
    vertex_est: &[u128],
    vertex_labels: &[Vec<NamedToken>],
    vertex_label_pop: &[Option<u64>],
    stats: &dyn PatternStats,
) -> Option<OrderCandidate> {
    let mut order: Vec<usize> = Vec::with_capacity(n_verts);
    let mut level_of: Vec<Option<usize>> = vec![None; n_verts];
    level_of[start_vid] = Some(0);
    order.push(start_vid);

    let start_rows = vertex_est[start_vid] as f64;
    let mut cur_rows = start_rows.max(MIN_SIMULATED_ROWS);
    let mut total_work = start_rows;

    let mut back_fanouts: Vec<f64> = Vec::new();

    while order.len() < n_verts {
        let mut best: Option<StepChoice> = None;

        for v in 0..n_verts {
            if level_of[v].is_some() {
                continue;
            }
            let Some(step) = step_cost(
                v,
                cur_rows,
                |u| level_of[u].is_some(),
                patterns,
                raw_edges,
                vertex_est,
                vertex_labels,
                vertex_label_pop,
                stats,
                &mut back_fanouts,
            ) else {
                continue;
            };

            let key = StepKey {
                out_factor: OrderedF64(step.out_factor),
                probe_work: OrderedF64(step.probe_work),
                back_count: std::cmp::Reverse(step.back_count),
                vertex_est: vertex_est[v],
                degree: std::cmp::Reverse(adj[v].len()),
                vid: v,
            };
            if best.as_ref().is_none_or(|b| key < b.key) {
                best = Some(StepChoice {
                    key,
                    vid: v,
                    out_factor: step.out_factor,
                    probe_work: step.probe_work,
                });
            }
        }

        let chosen = best?;
        let lvl = order.len();
        level_of[chosen.vid] = Some(lvl);
        order.push(chosen.vid);
        total_work += chosen.probe_work;
        cur_rows = (cur_rows * chosen.out_factor).max(MIN_SIMULATED_ROWS);
    }

    Some(OrderCandidate {
        order,
        level_of,
        total_work,
    })
}

fn choose_vertex_order(
    n_verts: usize,
    patterns: &[&PathPattern],
    raw_edges: &[RawEdge],
    adj: &[Vec<usize>],
    vertex_est: &[u128],
    vertex_occs: &[Vec<(usize, usize)>],
    stats: &dyn PatternStats,
) -> Option<(Vec<usize>, Vec<Option<usize>>)> {
    let vertex_labels = collect_vertex_labels(patterns, vertex_occs);
    let vertex_label_pop: Vec<Option<u64>> = vertex_labels
        .iter()
        .map(|labels| labels.iter().filter_map(|l| stats.label_rows(l)).min())
        .collect();

    if n_verts <= EXACT_DP_MAX_VERTS {
        return exact_subset_dp_order(
            n_verts,
            patterns,
            raw_edges,
            adj,
            vertex_est,
            &vertex_labels,
            &vertex_label_pop,
            stats,
        );
    }

    let best = (0..n_verts)
        .filter_map(|start_vid| {
            let cand = greedy_order_from(
                start_vid,
                n_verts,
                patterns,
                raw_edges,
                adj,
                vertex_est,
                &vertex_labels,
                &vertex_label_pop,
                stats,
            )?;
            let key = (
                OrderedF64(cand.total_work),
                vertex_est[start_vid],
                std::cmp::Reverse(adj[start_vid].len()),
                start_vid,
            );
            Some((key, cand))
        })
        .min_by(|(ka, _), (kb, _)| ka.cmp(kb))
        .map(|(_, cand)| cand)?;

    Some((best.order, best.level_of))
}
