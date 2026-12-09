//! The metadata a transaction carries (`tx.setMetaData` / `tx.getMetaData`).

use std::cell::RefCell;
use std::sync::Arc;

use relate_core::{Value, ValueMap};

/// One transaction's attached metadata map: the value `tx.setMetaData`
/// replaces and `tx.getMetaData` reads. An explicit transaction owns one for
/// its whole life, so it ends with the commit or the rollback and the next
/// transaction starts empty; every other statement is its own transaction
/// and uses the view's own slot, so nothing survives the statement.
#[derive(Default)]
pub struct TxMetadata(RefCell<Arc<ValueMap>>);

impl TxMetadata {
    /// Replace the attached map (never a merge).
    pub(crate) fn replace(&self, map: Arc<ValueMap>) {
        *self.0.borrow_mut() = map;
    }

    /// The attached map, the empty map when none was set.
    pub(crate) fn current(&self) -> Value {
        Value::Map(Arc::clone(&self.0.borrow()))
    }
}
