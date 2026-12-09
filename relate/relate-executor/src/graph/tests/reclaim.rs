//! ADR-0850: the commit-time reclaim of relationship deletes no pinned
//! snapshot can still see — the checkpoint GC's horizon rule at commit
//! time, bounded by the commit's own delete count.

use super::*;

/// ADR-0850: a rel created and deleted across two commits leaves no hop
/// behind once no pinned snapshot can see it — the commit-time reclaim.
#[test]
fn rel8_2700_commit_reclaims_unpinned_delete() {
    let g = Graph::default();
    let (a, b) = crate::graph::test_support::endpoints(&g);
    let r = crate::graph::test_support::doomed_rel(&g, a, b, "AT");
    g.begin_write().unwrap();
    g.delete_rel(r);
    let _r2 = g.create_rel(a, b, "AT".into(), Default::default()).unwrap();
    g.commit_write();
    assert_eq!(
        g.adj_len(a, relate_ir::Direction::Outgoing),
        1,
        "the deleted hop is pruned at commit"
    );
}

/// ADR-0850: a delete a pinned snapshot can still see is NOT reclaimed at
/// commit — the pin holds the horizon below the delete's stamp, so the
/// chain, its adjacency hop and the pinned read all survive.
#[test]
fn rel8_2700_pinned_snapshot_keeps_the_deleted_rel() {
    let g = Graph::default();
    let (a, b) = crate::graph::test_support::endpoints(&g);
    let r = crate::graph::test_support::doomed_rel(&g, a, b, "AT");

    let pin = g.pin_now().unwrap();
    let old_ts = pin.ts();
    g.begin_write().unwrap();
    g.delete_rel(r);
    g.commit_write();

    assert!(
        g.rel_ends_at(r, old_ts).is_some(),
        "the pinned snapshot still resolves the deleted rel"
    );
    assert!(
        g.adj_len(a, relate_ir::Direction::Outgoing) >= 1,
        "the pinned snapshot's hop stays in the adjacency"
    );
    drop(pin);

    // Once the pin is gone, the NEXT delete-bearing commit's horizon
    // passes the stamp — but this rel's commit already ran, so the chain
    // survives until the checkpoint GC; what matters here is the pinned
    // read above never lost it.
    assert!(g.rel_ends_at(r, g.commit_ts()).is_none());
}
