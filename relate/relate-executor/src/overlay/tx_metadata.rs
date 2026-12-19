//! The metadata a transaction carries (`tx.setMetaData` / `tx.getMetaData`).

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use relate_core::{Value, ValueMap};

/// One transaction's attached metadata map: the value `tx.setMetaData`
/// replaces and `tx.getMetaData` reads. An explicit transaction owns one for
/// its whole life, so it ends with the commit or the rollback and the next
/// transaction starts empty; every other statement is its own transaction
/// and uses the view's own slot, so nothing survives the statement.
#[derive(Clone, Default)]
pub struct TxMetadata(Arc<RwLock<Arc<ValueMap>>>);

impl TxMetadata {
    /// Replace the attached map (never a merge).
    pub(crate) fn replace(&self, map: Arc<ValueMap>) {
        *self.0.write().expect("tx metadata lock poisoned") = map;
    }

    /// The attached map, the empty map when none was set.
    pub(crate) fn current(&self) -> Value {
        Value::Map(Arc::clone(
            &*self.0.read().expect("tx metadata lock poisoned"),
        ))
    }

    /// Convert the metadata map to a `BTreeMap<String, Value>`.
    pub fn to_btree_map(&self) -> BTreeMap<String, Value> {
        let map = Arc::clone(&*self.0.read().expect("tx metadata lock poisoned"));
        (*map).clone().into()
    }
}
