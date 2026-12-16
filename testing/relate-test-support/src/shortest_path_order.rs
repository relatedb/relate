//! Shared REL8-3646 fixture: comma-separated `MATCH` queries that pair
//! endpoint-binding sibling patterns with selective path patterns
//! (`shortestPath()`, `allShortestPaths()`, keyword selective selectors).
//! Both the planner ordering unit tests (`relate-planner`) and the end-to-end
//! `PROFILE` integration tests (`relate`) iterate this one corpus so the two
//! layers never drift.

/// Seed graph where `p1` (`id: 1`) reaches `p2` (`id: 2`) in 1 `:KNOWS` hop,
/// `p2` reaches `p3` (`id: 3`), `p4` (`id: 4`) is disconnected, `p1`/`p2`
/// each have a `:LIVES` edge to a `:City`, and `:Target {id: 2}` joins `p2`
/// through `WHERE b.id = t.id`.
pub const SHORTEST_PATH_ORDER_SEED: &str =
    "CREATE (p1:Person {id: 1})-[:KNOWS]->(p2:Person {id: 2})-[:KNOWS]->(p3:Person {id: 3}), \
            (p4:Person {id: 4}), \
            (c1:City {name: 'A'}), (c2:City {name: 'B'}), \
            (p1)-[:LIVES]->(c1), (p2)-[:LIVES]->(c2), \
            (:Target {id: 2})";

/// Canonical planned pattern narration when `(a:Person)` and `(b:Person)` are
/// bound before `p = (a)-[:KNOWS*1..]-(b)`.
pub const CANONICAL_PAIR_PATTERNS: &str = "(a:Person), (b:Person), p = (a)-[:KNOWS*1..]-(b)";

/// One syntactic perturbation in [`SHORTEST_PATH_ORDER_PERTURBATIONS`].
#[derive(Clone, Copy, Debug)]
pub struct ShortestPathPerturbation {
    pub cypher: &'static str,
    /// Expected `PROFILE` plan-tree operator narrating the `MATCH` /
    /// `OPTIONAL MATCH` clause (`"Expand"` or `"Optional(Expand)"`).
    pub operator: &'static str,
    /// Expected planned pattern list at the start of the `MATCH` operator's
    /// `PROFILE` `details` (rendered by `plan_node::subject::pattern_texts`),
    /// proving sibling patterns precede `p = ...` in execution order.
    pub planned_patterns: &'static str,
}

/// Syntactic perturbations of distinct-endpoint selective path searches in a
/// single `MATCH` / `OPTIONAL MATCH` clause. Every query here must order its
/// non-selective endpoint/constraining sibling patterns ahead of `p = ...`
/// and return the 1-hop path `(id: 1)-[:KNOWS]->(id: 2)`.
pub const SHORTEST_PATH_ORDER_PERTURBATIONS: &[ShortestPathPerturbation] = &[
    ShortestPathPerturbation {
        cypher: "MATCH (a:Person {id: 1}), (b:Person {id: 2}), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
        operator: "Expand",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH (a:Person {id: 1}), p = shortestPath((a)-[:KNOWS*]-(b)), (b:Person {id: 2}) RETURN p",
        operator: "Expand",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH p = shortestPath((a)-[:KNOWS*]-(b)), (a:Person {id: 1}), (b:Person {id: 2}) RETURN p",
        operator: "Expand",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH (a:Person), (b:Person), p = shortestPath((a)-[:KNOWS*]-(b)) WHERE a.id = 1 AND b.id = 2 RETURN p",
        operator: "Expand",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH (a:Person {id: 1}), (b:Person {id: 2}), p = allShortestPaths((a)-[:KNOWS*]-(b)) RETURN p",
        operator: "Expand",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH p = allShortestPaths((a)-[:KNOWS*]-(b)), (a:Person {id: 1}), (b:Person {id: 2}) RETURN p",
        operator: "Expand",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH (a:Person {id: 1})-[:LIVES]->(c1:City), (b:Person {id: 2})-[:LIVES]->(c2:City), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
        operator: "Expand",
        planned_patterns: "(c1:City)<-[:LIVES]-(a:Person), (c2:City)<-[:LIVES]-(b:Person), p = (a)-[:KNOWS*1..]-(b)",
    },
    ShortestPathPerturbation {
        cypher: "MATCH (a:Person {id: 1}), (b:Person), (t:Target), p = shortestPath((a)-[:KNOWS*]-(b)) WHERE b.id = t.id RETURN p",
        operator: "Expand",
        planned_patterns: "(t:Target), (a:Person), (b:Person), p = (a)-[:KNOWS*1..]-(b)",
    },
    ShortestPathPerturbation {
        cypher: "OPTIONAL MATCH (a:Person {id: 1}), (b:Person {id: 2}), p = shortestPath((a)-[:KNOWS*]-(b)) RETURN p",
        operator: "Optional(Expand)",
        planned_patterns: CANONICAL_PAIR_PATTERNS,
    },
    ShortestPathPerturbation {
        cypher: "MATCH REPEATABLE ELEMENTS (a:Person {id: 1}), (b:Person {id: 2}), p = ANY SHORTEST (a)-[:KNOWS*1..5]-(b) RETURN p",
        operator: "Expand",
        planned_patterns: "(a:Person), (b:Person), p = (a)-[:KNOWS*1..5]-(b)",
    },
];
