//! A projection batch's pre-resolved plain `var.key` values (ADR-0734's
//! batch read): one store slice per item for the whole candidate chunk, so a
//! row builder reads a typed value instead of a point read per row. The
//! `ORDER BY`/`DISTINCT` key projection is resolved the same way — one store
//! slice per key for the batch, never an `eval::prop` point read per row.
//! Split from `post_merge.rs`, the funnel that calls it, to keep that file
//! under the size gate.

use relate_core::{Result, Value};
use relate_ir::Expr;
use relate_names::SmallName;

use crate::overlay::ExecGraph;
use crate::row::Row;

use super::classification::ProjectionClass;

/// One plain `var.key` item's fetched values, aligned to the batch's rows.
type BatchValues = Vec<Option<Value>>;

/// A batch's plainly-read `var.key` values: for a projection item that reads
/// one property of a node variable, the whole batch is resolved once through
/// the attached store's slice path (`ExecGraph::node_prop_batch`), so the row
/// projection reads a resolved value instead of a point read per row — the
/// batch projection `RETURN n.key`, a `DISTINCT n.key`, an expand's
/// `RETURN m.key`, and an `ORDER BY n.key` sort key each pay one slice per
/// batch (ADR-0734's batch read).
pub(crate) struct BatchProps {
    /// One slot per [`ProjectionClass::value_items`] entry: the index into
    /// [`Self::fetched`] when the batch read answered the item, `None` when
    /// it did not (not a plain `var.key`, a binding the graph-first read
    /// cannot answer, or a store decline) — the per-row evaluator then
    /// answers the item.
    items: Vec<Option<usize>>,
    /// One fetched slice per distinct `(var, key)`, shared by every item or
    /// `ORDER BY` key that reads it — moved, never cloned, so a repeated key
    /// costs one vector.
    fetched: Vec<((SmallName, SmallName), BatchValues)>,
    /// One slot per [`ProjectionClass::order_keys`] key: the resolved pair and
    /// the [`Self::fetched`] index when the batch read answered the key,
    /// `None` when the per-row evaluator still answers it (a non-`var.key`
    /// key, a key whose variable the projection rebinds, or a store decline).
    order: Vec<Option<((SmallName, SmallName), usize)>>,
}

impl BatchProps {
    /// Resolve the batch's plain `var.key` items and `ORDER BY` keys, one
    /// slice per distinct `(var, key)`. A store decode error travels: the
    /// batch read is the answer, never a silently-null one.
    pub(crate) fn resolve(
        graph: &ExecGraph<'_>,
        class: &ProjectionClass<'_>,
        batch: &[Row],
    ) -> Result<BatchProps> {
        let mut items: Vec<Option<usize>> = Vec::with_capacity(class.value_items().len());
        // One fetch per distinct `(var, key)`, shared by every item or key
        // reading it.
        let mut fetched: Vec<((SmallName, SmallName), BatchValues)> = Vec::new();
        for (_, slot) in class.value_items() {
            let Some((var, key, key_id)) = plain_property(slot.expr()) else {
                items.push(None);
                continue;
            };
            items.push(resolve_pair(graph, batch, var, key, *key_id, &mut fetched)?);
        }
        // The parked `ORDER BY` keys are the same plain `var.key` read: the
        // sort key's value is one slice for the batch, never a per-row
        // `eval::prop` point read. A key whose variable a projection item
        // rebinds is left to the per-row evaluator — `ORDER BY n.key` reads
        // the projected `n`, which a batch resolved from the incoming node
        // would not answer.
        let mut order: Vec<Option<((SmallName, SmallName), usize)>> =
            Vec::with_capacity(class.order_keys.len());
        for expr in class.order_keys.exprs() {
            let Some((var, key, key_id)) = plain_property(expr) else {
                order.push(None);
                continue;
            };
            if var.with_str(|name| class.value_items().any(|(out, _)| out == name)) {
                order.push(None);
                continue;
            }
            let pair = (var.clone(), key.clone());
            order.push(
                resolve_pair(graph, batch, var, key, *key_id, &mut fetched)?
                    .map(|index| (pair, index)),
            );
        }
        Ok(BatchProps {
            items,
            fetched,
            order,
        })
    }

    /// Item `index`'s value at batch row `row` when the batch read answered
    /// it; `None` leaves the item to the per-row evaluator.
    pub(crate) fn value(&self, index: usize, row: usize) -> Option<Value> {
        let fetched = self.items.get(index).copied().flatten()?;
        Some(self.fetched[fetched].1[row].clone().unwrap_or(Value::Null))
    }

    /// `ORDER BY` key `expr`'s value at batch row `row` when the batch read
    /// answered it; `None` leaves the key to the per-row evaluator. A resolved
    /// absent cell is `Some(Value::Null)`.
    pub(crate) fn order_value(&self, expr: &Expr, row: usize) -> Option<Value> {
        let (var, key, _) = plain_property(expr)?;
        let (_, fetched) = self
            .order
            .iter()
            .flatten()
            .find(|((known_var, known_key), _)| known_var == var && known_key == key)?;
        Some(self.fetched[*fetched].1[row].clone().unwrap_or(Value::Null))
    }
}

/// Item `index`'s value at batch row `row` when the batch resolved it, else
/// the per-row evaluator's answer (`eval`). The store-off fold passes `None`
/// for `props`, so every item evaluates per row exactly as before the batch
/// funnel; the two row-assembly shapes share this one spelling.
pub(crate) fn item_or_eval(
    props: Option<&BatchProps>,
    index: usize,
    row: usize,
    eval: impl FnOnce() -> Result<Value>,
) -> Result<Value> {
    match props.and_then(|props| props.value(index, row)) {
        Some(value) => Ok(value),
        None => eval(),
    }
}

/// One plain `var.key` expression's parts: the variable, the key and the key's
/// resolved token. `None` for any other expression shape — the per-row
/// evaluator answers it.
fn plain_property(
    expr: &Expr,
) -> Option<(
    &SmallName,
    &SmallName,
    &relate_names::Token<relate_names::PropKeyId>,
)> {
    let Expr::Property {
        expr: base,
        key,
        key_id,
    } = expr
    else {
        return None;
    };
    let Expr::Variable(var) = base.as_ref() else {
        return None;
    };
    Some((var, key, key_id))
}

/// Resolve one plain `var.key` read for the whole batch into `fetched`,
/// returning the fetched slot's index, or `None` when the batch cannot answer
/// it (a non-node, virtual or deleted binding) so the per-row evaluator
/// answers it. A decode error travels.
fn resolve_pair(
    graph: &ExecGraph<'_>,
    batch: &[Row],
    var: &SmallName,
    key: &SmallName,
    key_id: relate_names::Token<relate_names::PropKeyId>,
    fetched: &mut Vec<((SmallName, SmallName), BatchValues)>,
) -> Result<Option<usize>> {
    // `eval::prop` is graph-first for a bound node — it reads the store,
    // never the node's own map (only a virtual entity falls back to it), and
    // it refuses a node the current row batch deleted. The batch read answers
    // exactly that shape, so it keeps to a bound, live, non-virtual node on
    // every row and leaves every other binding to the per-row evaluator.
    let mut ids = Vec::with_capacity(batch.len());
    for row in batch {
        match row.get_name(var) {
            Some(Value::Node(node))
                if !relate_core::is_virtual_id(node.id) && !graph.is_deleted_node(node.id) =>
            {
                ids.push(node.id)
            }
            _ => return Ok(None),
        }
    }
    let pair = (var.clone(), key.clone());
    if let Some(index) = fetched.iter().position(|(known, _)| *known == pair) {
        return Ok(Some(index));
    }
    let mut values: Vec<Option<Value>> = vec![None; ids.len()];
    graph.node_prop_batch(&ids, &(key.clone(), key_id), &mut values)?;
    let index = fetched.len();
    fetched.push((pair, values));
    Ok(Some(index))
}
