//! REL8-2651: a `NEXT` boundary whose stage ends in `RETURN` is a `WITH`.
//!
//! `stmt1 RETURN items NEXT stmt2` hands stmt2 exactly the rows and columns
//! `stmt1 WITH items stmt2` does, so the two lower to one clause list and
//! take the streaming projection path (ADR-0555) instead of a separate
//! stage that holds its rows and clones them into the next stage's seeds.
//! Stages that cannot fuse keep their own stage: a UNION on either side
//! (the parts share one seed bag), a stage that ends without a `RETURN`
//! (the ADR-0287 unit-output seeding), and a next stage opening on a
//! conditional (per-row branch state) or a `USE` (which must open a
//! statement).

use relate_ir as mdb;

/// Fuse every fusable boundary of `query`'s `NEXT` chain. The tail is
/// fused first, so one pass at the head suffices and a boundary that cannot
/// fuse never hides a fusable one behind it.
pub(super) fn fuse_next_returns(mut query: mdb::Query) -> mdb::Query {
    if let Some(next) = query.next.take() {
        query.next = Some(Box::new(fuse_next_returns(*next)));
    }
    fuse_one(&mut query);
    query
}

/// Whether `query`'s boundary to its next stage fuses: one part each side,
/// the stage ends in a `RETURN` whose every column is named by the `WITH`
/// rules (an alias, or a canonical name — a bare variable or map
/// projection), and the next stage does not open on a clause that must
/// stay first in its statement or evaluates per row. An unaliased
/// expression stays a stage boundary, so the planner's NEXT-tail
/// refusal ("expression in RETURN followed by NEXT must use AS") still
/// fires on it.
fn boundary_is_fusable(query: &mdb::Query) -> bool {
    let (Some(next), [part]) = (query.next.as_deref(), query.parts.as_slice()) else {
        return false;
    };
    let [next_part] = next.parts.as_slice() else {
        return false;
    };
    // The VALUE-isolation rule of the boundary, one spelling over both
    // sides: a brace-isolated list on either side's part, or a
    // statement-level list opening the next stage, keeps the stage (the
    // definitions scope over their own statement; a fused `WITH` cannot
    // carry them). This side's statement-level list does not: it scopes
    // over the whole NEXT chain, so the fused clauses stay inside it.
    if !part.value_defs.is_empty()
        || !next.value_defs.is_empty()
        || !next_part.value_defs.is_empty()
    {
        return false;
    }
    let Some(mdb::Clause::Return { items, .. }) = part.clauses.last() else {
        return false;
    };
    let named = items.iter().all(|item| {
        !matches!(item.expr, mdb::Expr::Star)
            && (item.alias.is_some() || mdb::canonical_name(&item.expr).is_some())
    });
    named
        && !matches!(
            next_part.clauses.first(),
            Some(mdb::Clause::Conditional { .. } | mdb::Clause::Use { .. })
        )
}

/// Fuse `query`'s next stage into its one part when the boundary is
/// fusable; `false` (and `query` untouched) otherwise.
fn fuse_one(query: &mut mdb::Query) -> bool {
    if !boundary_is_fusable(query) {
        return false;
    }
    let part = &mut query.parts[0];
    let Some(mdb::Clause::Return {
        distinct,
        group_by,
        items,
        order,
        skip,
        limit,
    }) = part
        .clauses
        .pop_if(|c| matches!(c, mdb::Clause::Return { .. }))
    else {
        return false;
    };
    let mut next = *query
        .next
        .take()
        .expect("a fusable boundary has a next stage");
    part.clauses.push(mdb::Clause::With {
        distinct,
        group_by,
        items,
        order,
        skip,
        where_clause: None,
        limit,
        origin: mdb::WithOrigin::Explicit,
    });
    part.clauses.extend(next.parts.remove(0).clauses);
    query.next = next.next.take();
    true
}

#[cfg(test)]
mod tests {
    use relate_ir as mdb;

    use crate::parse_and_lower;

    fn lowered(cypher: &str) -> mdb::Query {
        parse_and_lower(cypher).unwrap()
    }

    fn clause_kinds(part: &mdb::SingleQuery) -> Vec<&'static str> {
        part.clauses
            .iter()
            .map(|c| match c {
                mdb::Clause::With { .. } => "with",
                mdb::Clause::Return { .. } => "return",
                mdb::Clause::Match { .. } => "match",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn a_returning_stage_fuses_into_a_with() {
        let q = lowered("MATCH (a) RETURN a, a.x AS x NEXT RETURN count(*) AS n");
        assert!(q.next.is_none());
        assert_eq!(clause_kinds(&q.parts[0]), ["match", "with", "return"]);
        let mdb::Clause::With { items, .. } = &q.parts[0].clauses[1] else {
            panic!("the boundary is a WITH");
        };
        // A bare variable keeps its canonical name; nothing is fabricated.
        let aliases: Vec<_> = items
            .iter()
            .map(|i| i.alias.as_ref().map(|a| a.to_string()))
            .collect();
        assert_eq!(aliases, [None, Some("x".to_string())]);
    }

    #[test]
    fn a_chain_fuses_front_to_back() {
        let q = lowered("RETURN 1 AS a NEXT RETURN a + 1 AS b NEXT RETURN b + 1 AS c");
        assert!(q.next.is_none());
        assert_eq!(clause_kinds(&q.parts[0]), ["with", "with", "return"]);
    }

    #[test]
    fn a_boundary_that_cannot_fuse_does_not_hide_a_later_one() {
        let q =
            lowered("RETURN 1 AS a UNION ALL RETURN 2 AS a NEXT RETURN a AS b NEXT RETURN b AS c");
        let next = q.next.as_ref().expect("the UNION boundary stays a stage");
        assert!(next.next.is_none(), "the later boundary fused");
        assert_eq!(clause_kinds(&next.parts[0]), ["with", "return"]);
    }

    #[test]
    fn a_stage_that_cannot_fuse_keeps_its_boundary() {
        for cypher in [
            // UNION on the left or right shares the seed bag across parts.
            "RETURN 1 AS a UNION ALL RETURN 2 AS a NEXT RETURN a AS b",
            "RETURN 1 AS a NEXT RETURN a AS b UNION ALL RETURN 2 AS b",
            // `RETURN *` keeps the planner's empty-scope refusal.
            "RETURN * NEXT RETURN 1 AS x",
            // An unaliased expression stays a stage, so the planner's
            // NEXT-tail refusal still applies to it.
            "MATCH (a) RETURN a.x NEXT RETURN 1 AS n",
            // No RETURN: the ADR-0287 unit-output seeding owns the boundary.
            "CREATE (n:N) NEXT MATCH (m) RETURN m",
            // A `USE` must be the first clause of its statement.
            "RETURN 1 AS a NEXT USE neo4j RETURN a AS b",
            // A conditional next stage evaluates per row.
            "RETURN 1 AS a NEXT WHEN a > 0 THEN { RETURN 1 AS x } ELSE { RETURN 2 AS x }",
            // Braced VALUE definitions isolate their stage from fusion.
            "{ VALUE x = 1 RETURN 2 AS a } NEXT RETURN a",
            "RETURN 2 AS a NEXT { VALUE y = 3 RETURN a + y AS b }",
        ] {
            assert!(lowered(cypher).next.is_some(), "{cypher}");
        }
    }

    #[test]
    fn procedure_level_value_keeps_next_stage_fusable() {
        let q = lowered("VALUE x = 1 RETURN 2 AS a NEXT RETURN a + x AS y");
        assert!(q.next.is_none());
        assert_eq!(q.value_defs.len(), 1);
        assert_eq!(clause_kinds(&q.parts[0]), ["with", "return"]);
    }
}
