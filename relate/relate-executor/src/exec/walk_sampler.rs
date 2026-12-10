//! Opt-in fixed-seed budgeted walk sampler for high-uncertainty patterns
//! (`RELATE_PLAN_SAMPLE_BUDGET`).
//!
//! When a pattern orientation carries high hop-degree skew (`uncertainty >= 10.0`)
//! and the caller has opted into plan-time sampling, this module runs a bounded,
//! deterministic wander-join / Horvitz–Thompson work probe from the chosen
//! endpoint, spending at most `budget` index/adjacency lookups.

use std::collections::BTreeMap;

use relate_core::{NodeId, Value};
use relate_ir::{Direction, Expr, NodePattern, PathPattern};
use relate_names::TokenResolver;

use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::pattern_walk::node_candidate_stream;
use crate::row::Row;
use crate::store::RelTypes;

use super::candidates::node_ok;
use super::parallel::BatchSource;

/// Fixed deterministic seed (`"RELATESM"` in ASCII) so plan choices are
/// reproducible across runs.
const SAMPLE_SEED: u64 = 0x5245_4C41_5445_534D;

/// Maximum start candidates pulled before running random walks so multi-hop
/// probes keep lookup budget for downstream hops.
const MAX_START_SAMPLES: usize = 64;

/// Deterministic SplitMix64 PRNG (zero external dependencies).
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }
}

struct CompiledHop<'a> {
    dir: Direction,
    types: RelTypes,
    next_node: &'a NodePattern,
}

fn hop_direction(rel_dir: Direction, reverse: bool) -> Direction {
    if reverse {
        rel_dir.flip()
    } else {
        rel_dir
    }
}

/// Estimate cumulative traversal work for one orientation of `path` using at
/// most `budget` index/adjacency lookups on `graph`.
///
/// Returns `None` when `path` is not a fixed-length chain, when `budget == 0`,
/// or when candidate/probe evaluation errors or declines.
pub(crate) fn sample_walk_work(
    graph: &Graph,
    params: &BTreeMap<String, Value>,
    path: &PathPattern,
    reverse: bool,
    where_conjuncts: &[&Expr],
    budget: usize,
) -> Option<u128> {
    if budget == 0
        || path.needs_gpm()
        || path.rels.is_empty()
        || path.nodes.len() != path.rels.len() + 1
        || path.rels.iter().any(|r| r.var_length || r.quantified)
    {
        return None;
    }

    let exec_graph = ExecGraph::read(graph);
    let ts = graph.commit_ts();
    let seed_row = Row::default();
    let owned_conjuncts: Vec<Expr> = where_conjuncts.iter().map(|e| (*e).clone()).collect();

    let start_node = if reverse {
        path.nodes.last()?
    } else {
        path.nodes.first()?
    };

    let resolve_rel = |rel: &relate_ir::RelPattern| {
        graph.rel_types_of(rel, |name, tok| tok.id_or_else(|| graph.resolve(name).id()))
    };
    let hops: Vec<CompiledHop<'_>> = if reverse {
        path.rels
            .iter()
            .enumerate()
            .rev()
            .map(|(i, rel)| CompiledHop {
                dir: hop_direction(rel.direction, true),
                types: resolve_rel(rel),
                next_node: &path.nodes[i],
            })
            .collect()
    } else {
        path.rels
            .iter()
            .enumerate()
            .map(|(i, rel)| CompiledHop {
                dir: hop_direction(rel.direction, false),
                types: resolve_rel(rel),
                next_node: &path.nodes[i + 1],
            })
            .collect()
    };

    let stream =
        node_candidate_stream(&exec_graph, start_node, &seed_row, params, &owned_conjuncts).ok()?;
    let est_stream_len = super::parallel_budget::stream_estimated_len(&stream, &exec_graph);

    let mut remaining = budget;
    let start_cap = MAX_START_SAMPLES.min(remaining.max(1));
    let mut admitted_starts: Vec<NodeId> = Vec::with_capacity(start_cap);
    let mut scanned_starts: usize = 0;

    let _ = BatchSource::Serial(&stream).for_each_batch(&exec_graph, |batch| {
        for &id in batch {
            if remaining == 0 || admitted_starts.len() >= start_cap {
                return Ok(());
            }
            remaining -= 1;
            scanned_starts += 1;
            if node_ok(&exec_graph, id, start_node, &seed_row, params).unwrap_or(false) {
                admitted_starts.push(id);
            }
        }
        Ok(())
    });

    if scanned_starts == 0 {
        return Some(0);
    }
    if admitted_starts.is_empty() {
        // Scanned up to `scanned_starts` candidates with 0 admitted: work is
        // proportional to the scan itself.
        return Some(est_stream_len.max(scanned_starts) as u128);
    }

    let total_admitted_est = if scanned_starts >= est_stream_len {
        admitted_starts.len() as u128
    } else {
        ((est_stream_len as u128).saturating_mul(admitted_starts.len() as u128)
            / (scanned_starts as u128))
            .max(admitted_starts.len() as u128)
    };

    let mut rng = SplitMix64::new(SAMPLE_SEED ^ u64::from(reverse));
    let mut total_sample_work: u128 = 0;
    let mut walked_starts: u128 = 0;

    for &start_id in &admitted_starts {
        if remaining == 0 {
            break;
        }
        walked_starts += 1;
        let mut cur = start_id;
        let mut mult: u128 = 1;
        let mut start_work: u128 = 1;

        for (hop_idx, hop) in hops.iter().enumerate() {
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            let deg = graph.typed_adj_len(cur, hop.dir, &hop.types);
            start_work = start_work.saturating_add(mult.saturating_mul(deg as u128));
            if deg == 0 || hop_idx + 1 == hops.len() || remaining == 0 {
                break;
            }
            let pick = rng.next_usize(deg);
            let mut seen = 0usize;
            let mut chosen: Option<NodeId> = None;
            let _ = graph.try_for_each_hop_resolved_at(cur, hop.dir, ts, &hop.types, |_, peer| {
                if seen == pick {
                    chosen = Some(peer);
                    return Err(());
                }
                seen += 1;
                Ok(())
            });
            remaining = remaining.saturating_sub(1);
            let Some(next_id) = chosen else {
                break;
            };
            if !node_ok(&exec_graph, next_id, hop.next_node, &seed_row, params).unwrap_or(false) {
                break;
            }
            mult = mult.saturating_mul(deg as u128);
            cur = next_id;
        }
        total_sample_work = total_sample_work.saturating_add(start_work);
    }

    if walked_starts == 0 {
        return None;
    }
    let scaled = total_admitted_est.saturating_mul(total_sample_work) / walked_starts;
    Some(scaled.max(total_admitted_est))
}
