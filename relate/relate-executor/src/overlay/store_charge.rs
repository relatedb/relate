//! The statement's engine-level store charge (ADR-0734 point 9): the
//! attached columnar store's decoded-cache growth, drained once per batch
//! off the store's own dirty gate, held as an
//! [`relate_core::tokens::EngineCharge`] on the statement's ledger — it raises the
//! statement's working-set peak and pool reservation, never a clause's
//! per-operator peak — and reported as the PROFILE root's store working
//! set. Beside the read funnels that call the drain (`reads.rs`), the
//! clause tick's counter snapshot (`store_pushdown_counters`), and the
//! shared-by-workers charge cell the view carries for it.

use relate_core::Result;

use super::ExecGraph;

impl ExecGraph<'_> {
    /// The attached store's PROFILE engagement counters (ADR-0734), all
    /// zeros without a store — the clause tick's snapshot reads them
    /// through here.
    pub(crate) fn store_pushdown_counters(&self) -> crate::metrics::StorePushdownCounters {
        self.base.store_pushdown_counters()
    }

    /// Drain the attached store's retained-bytes growth into this
    /// statement's engine-level store charge (ADR-0734 point 9) — once
    /// per batch, through the store's own dirty gate, so a batch that
    /// decoded nothing pays one relaxed load and no ledger work. The
    /// charge is engine-level: it raises the statement's working-set peak
    /// and pool reservation, never a clause's per-operator peak, and its
    /// bytes are the statement's store working-set term. Each growth is
    /// charged exactly once (the store's take empties its pending sum);
    /// an eviction settles the charge down, floored at zero.
    pub(crate) fn charge_store_batch(&self) -> Result<()> {
        let Some(store) = self.resolved_store() else {
            return Ok(());
        };
        let delta = store.take_pending_charge();
        if delta == 0 {
            return Ok(());
        }
        let mut charge = self
            .store_charge
            .lock()
            .expect("the store charge lock is never held across a panic");
        match charge.as_mut() {
            Some(charge) => charge.resize(charge.bytes().saturating_add_signed(delta)),
            None => {
                // The caches start empty, so the first drain is a growth:
                // its sum cannot go below zero before a drain has reset it.
                let bytes = u64::try_from(delta).expect("the first store charge drain grows");
                *charge = Some(relate_core::tokens::EngineCharge::retain(bytes)?);
                Ok(())
            }
        }
    }

    /// The statement's engine-level store working set (ADR-0734 point 9):
    /// the decoded-cache growth its batches charged this statement, `0`
    /// when the store never grew one — the PROFILE root's store term.
    pub(crate) fn store_working_set_bytes(&self) -> u64 {
        self.store_charge
            .lock()
            .expect("the store charge lock is never held across a panic")
            .as_ref()
            .map_or(0, relate_core::tokens::EngineCharge::bytes)
    }
}
