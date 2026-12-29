//! The statement's engine-level store charge (ADR-1065 point 9): the batch
//! drain takes the attached store's gated pending sum once per batch,
//! grows one engine-level [`relate_core::tokens::WorkspaceCharge`] — which
//! raises the statement's working-set peak and pool reservation and enters
//! no clause's per-operator peak — and reports as the statement's store
//! working set.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use relate_core::atomic64::AtomicI64;

use relate_core::tokens::{
    current_statement_peak_working_set_bytes, enter_working_set_scope, workspace_meter,
    LedgerGuard, TokenLedger,
};

use super::*;
use crate::graph::test_support::TestStore;

/// One attached store whose next drain answers `pending`, with the handle
/// kept so a test can script the following batches.
fn scripted_store(pending: i64) -> (Arc<TestStore>, Arc<dyn crate::graph::PropStore>) {
    let store = Arc::new(TestStore {
        kids: vec![relate_names::PropKeyId::from_raw(1)],
        pending_charge: AtomicI64::new(pending),
        ..TestStore::default()
    });
    let attached: Arc<dyn crate::graph::PropStore> = Arc::clone(&store) as Arc<_>;
    (store, attached)
}

/// The drain charges the store's growth once, as an engine-level term: an
/// open clause window sees none of it, the statement's peak and the
/// statement term do, and a clean store's next drain moves nothing.
#[test]
fn a_batch_drain_charges_the_store_growth_once_engine_level() {
    let graph = Graph::default();
    let (store, attached) = scripted_store(4096);
    assert!(graph.attach_prop_store(attached));
    let mut ledger = TokenLedger::unbounded();
    let _guard = LedgerGuard::install(&mut ledger);
    let view = ExecGraph::read(&graph);

    // The clause window is open across the drain: the store's growth must
    // not enter its per-operator peak.
    let clause = enter_working_set_scope();
    view.charge_store_batch().unwrap();
    assert_eq!(
        view.store_working_set_bytes(),
        4096,
        "the statement's store term is the drained growth"
    );
    assert_eq!(
        clause.finish(),
        0,
        "the store term is engine-level, never a per-operator peak"
    );
    assert_eq!(
        workspace_meter().unwrap().0,
        0,
        "the store term is not clause workspace"
    );
    assert_eq!(current_statement_peak_working_set_bytes(), 4096);

    // The drain emptied the store's pending sum: the next batch's drain
    // moves nothing and the term holds.
    view.charge_store_batch().unwrap();
    assert_eq!(view.store_working_set_bytes(), 4096);

    // A later batch's growth adds to the same term.
    store.pending_charge.store(2048, Ordering::Relaxed);
    view.charge_store_batch().unwrap();
    assert_eq!(view.store_working_set_bytes(), 6144);
    assert_eq!(current_statement_peak_working_set_bytes(), 6144);

    // An eviction settles the charge down (floored at zero), never below.
    store.pending_charge.store(-8192, Ordering::Relaxed);
    view.charge_store_batch().unwrap();
    assert_eq!(view.store_working_set_bytes(), 0);
}

/// The store outlives the statement, so a statement's first drain can open
/// with a net eviction — an earlier statement's cache growth shrinking. That
/// drain charges nothing (the term is floored at zero) and the statement's
/// next growth charges from there, exactly as an eviction after a growth
/// settles.
#[test]
fn a_statement_that_opens_on_an_eviction_charges_nothing() {
    let graph = Graph::default();
    let (store, attached) = scripted_store(-8192);
    assert!(graph.attach_prop_store(attached));
    let mut ledger = TokenLedger::unbounded();
    let _guard = LedgerGuard::install(&mut ledger);
    let view = ExecGraph::read(&graph);

    view.charge_store_batch().unwrap();
    assert_eq!(
        view.store_working_set_bytes(),
        0,
        "a net eviction before the statement charged anything charges nothing"
    );

    // The same statement's later growth charges on its own.
    store.pending_charge.store(1024, Ordering::Relaxed);
    view.charge_store_batch().unwrap();
    assert_eq!(view.store_working_set_bytes(), 1024);
}

/// No store, no term: the drain is a no-op and the statement reports zero,
/// so a store-off statement's PROFILE carries no store working set.
#[test]
fn a_storeless_statement_charges_nothing() {
    let graph = Graph::default();
    let mut ledger = TokenLedger::unbounded();
    let _guard = LedgerGuard::install(&mut ledger);
    let view = ExecGraph::read(&graph);
    view.charge_store_batch().unwrap();
    assert_eq!(view.store_working_set_bytes(), 0);
    assert_eq!(current_statement_peak_working_set_bytes(), 0);
}
