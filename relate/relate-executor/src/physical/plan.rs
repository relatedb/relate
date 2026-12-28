//! Physical plan and composable physical operators (ADR-0914).

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Error, NodeId, Result, Value};
use relate_names::{NamedToken, PropKeyId};

use crate::eval::bytecode::NodeBytecode;
use crate::overlay::ExecGraph;
use crate::row::Row;

/// An integer slot value in a physical operator's execution frame.
#[derive(Clone, Debug, Default, PartialEq)]
#[allow(dead_code)]
pub(crate) enum SlotValue {
    #[default]
    Empty,
    Node(NodeId),
    Value(Value),
}

/// A resolved or parameter-bound index lookup key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LookupKey {
    Literal(Value),
    Param(Box<str>),
}

impl LookupKey {
    pub(crate) fn resolve(&self, params: &BTreeMap<String, Value>) -> Result<Value> {
        match self {
            Self::Literal(val) => Ok(val.clone()),
            Self::Param(name) => params
                .get(name.as_ref())
                .cloned()
                .ok_or_else(|| Error::parameters_missing([name.as_ref()])),
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Literal(v) => usize::try_from(v.logical_bytes()).unwrap_or(usize::MAX),
                Self::Param(p) => p.len(),
            }
    }
}

/// A projected physical expression evaluated over a slot frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PhysicalExpr {
    Literal(Value),
    Param(Box<str>),
    NodeProp {
        slot: u16,
        key: NamedToken<PropKeyId>,
    },
    NodeId(u16),
    ElementId(u16),
    Labels(u16),
    NodeSlot(u16),
    General {
        expr: relate_ir::Expr,
        bindings: Box<[(Box<str>, u16)]>,
    },
}

#[inline]
fn frame_node(frame: &[SlotValue], slot: u16) -> Option<NodeId> {
    match frame.get(slot as usize) {
        Some(SlotValue::Node(nid)) => Some(*nid),
        _ => None,
    }
}

impl PhysicalExpr {
    pub(crate) fn eval(
        &self,
        view: &ExecGraph<'_>,
        params: &BTreeMap<String, Value>,
        frame: &[SlotValue],
    ) -> Result<Value> {
        match self {
            Self::Literal(val) => Ok(val.clone()),
            Self::Param(name) => params
                .get(name.as_ref())
                .cloned()
                .ok_or_else(|| Error::parameters_missing([name.as_ref()])),
            Self::NodeProp { slot, key } => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                Ok(view.node_prop_resolved(nid, key)?.unwrap_or(Value::Null))
            }
            Self::NodeId(slot) => Ok(frame_node(frame, *slot).map_or(Value::Null, Value::Int)),
            Self::ElementId(slot) => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                let eid = relate_core::node_element_id(nid, view.namespace()).ok_or_else(|| {
                    Error::execution("elements of this namespace have no element ids")
                })?;
                Ok(Value::String(eid.into()))
            }
            Self::Labels(slot) => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                let Some(labels) = view.node_labels(nid) else {
                    return Ok(Value::Null);
                };
                Ok(Value::string_list(labels))
            }
            Self::NodeSlot(slot) => {
                let Some(nid) = frame_node(frame, *slot) else {
                    return Ok(Value::Null);
                };
                Ok(view.node_value(nid))
            }
            Self::General { expr, bindings } => {
                let mut row = Row::new();
                for (name, slot) in bindings.iter() {
                    let val = match frame.get(*slot as usize) {
                        Some(SlotValue::Node(nid)) => view.node_value(*nid),
                        Some(SlotValue::Value(v)) => v.clone(),
                        _ => Value::Null,
                    };
                    row.insert_name(name.as_ref(), val);
                }
                crate::eval::eval(view, &row, expr, params)
            }
        }
    }

    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::Literal(v) => usize::try_from(v.logical_bytes()).unwrap_or(usize::MAX),
                Self::Param(p) => p.len(),
                Self::NodeProp { key, .. } => key.0.with_str(|text| text.len()),
                Self::NodeId(_) | Self::ElementId(_) | Self::Labels(_) | Self::NodeSlot(_) => 0,
                Self::General { bindings, .. } => bindings
                    .iter()
                    .map(|(b, _)| b.len() + std::mem::size_of::<(Box<str>, u16)>())
                    .sum::<usize>(),
            }
    }
}

/// Composable physical execution operators over fixed integer slot frames.
#[derive(Debug)]
pub(crate) enum PhysicalOp {
    ConstantProject {
        items: Box<[PhysicalExpr]>,
    },
    NodeIndexSeek {
        label: Box<str>,
        key: Box<str>,
        lookup: LookupKey,
        out_slot: u16,
    },
    NodeScan {
        label: Option<Box<str>>,
        out_slot: u16,
    },
    Filter {
        input: Box<PhysicalOp>,
        slot: u16,
        predicate: NodeBytecode,
    },
    /// The ungrouped row count over its input's rows (ADR-0914): it answers
    /// from the serving store's zone maps and encoded mask under the
    /// filter's pushed predicate, and falls back to the row evaluator's
    /// compiled-predicate count — the one aggregate the physical engine
    /// serves, reusing [`crate::exec::AggAccum`] rather than a new evaluator.
    Count {
        input: Box<PhysicalOp>,
    },
    /// The grouped row count over its input's rows (ADR-1065): one output
    /// row per distinct value of the grouping key — a carried property of
    /// the matched node or its id — with that group's row count. Each
    /// chunk folds through the serving store's [`crate::graph::PropStore::fold`]
    /// per the executor-computed group slots, and a store decline (or no
    /// store) counts the rows through the aggregate accumulator, so neither
    /// arm carries a second aggregate evaluator.
    GroupedCount {
        input: Box<PhysicalOp>,
        /// The grouping key's read: `n.k` or `id(n)` of the scanned node.
        key: PhysicalExpr,
        /// Whether the key is the first output column (`RETURN n.k,
        /// count(*)`) or the second (`RETURN count(*), n.k`).
        key_first: bool,
    },
    Project {
        input: Box<PhysicalOp>,
        items: Box<[PhysicalExpr]>,
        slot_count: u16,
    },
    Limit {
        input: Box<PhysicalOp>,
        skip: usize,
        limit: Option<usize>,
    },
}

impl PhysicalOp {
    pub(crate) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match self {
                Self::ConstantProject { items } => {
                    items.iter().map(|it| it.estimated_bytes()).sum::<usize>()
                        + items.len() * std::mem::size_of::<PhysicalExpr>()
                }
                Self::NodeIndexSeek {
                    label, key, lookup, ..
                } => label.len() + key.len() + lookup.estimated_bytes(),
                Self::NodeScan { label, .. } => label.as_ref().map_or(0, |l| l.len()),
                Self::Filter {
                    input, predicate, ..
                } => input.estimated_bytes() + predicate.estimated_bytes(),
                Self::Count { input } => input.estimated_bytes(),
                Self::GroupedCount { input, key, .. } => {
                    input.estimated_bytes() + key.estimated_bytes()
                }
                Self::Project { input, items, .. } => {
                    input.estimated_bytes()
                        + items.iter().map(|it| it.estimated_bytes()).sum::<usize>()
                        + items.len() * std::mem::size_of::<PhysicalExpr>()
                }
                Self::Limit { input, .. } => input.estimated_bytes(),
            }
    }

    /// Whether the plan folds a row count through the serving store (ADR-1065):
    /// the count operators answer from the store's zone maps, encoded mask and
    /// aggregate fold, so a statement with no serving store keeps the
    /// interpreter's own count fold — the store-free engine's route — rather
    /// than the physical count's serial one.
    pub(crate) fn folds_through_the_store(&self) -> bool {
        match self {
            Self::Count { .. } | Self::GroupedCount { .. } => true,
            Self::Filter { input, .. }
            | Self::Project { input, .. }
            | Self::Limit { input, .. } => input.folds_through_the_store(),
            Self::ConstantProject { .. } | Self::NodeIndexSeek { .. } | Self::NodeScan { .. } => {
                false
            }
        }
    }
}

/// An immutable, cacheable physical execution plan (ADR-0914).
#[derive(Debug)]
pub struct PhysicalPlan {
    pub columns: Arc<[String]>,
    pub(crate) root: PhysicalOp,
    /// Parameters referenced inside inline node pattern property maps
    /// (`MATCH (n:L {p: $x})`) that must satisfy [`crate::props::check_property_value`]
    /// at execution entry (LABS-668).
    pub(crate) pattern_prop_params: Box<[Box<str>]>,
}

impl PhysicalPlan {
    pub fn estimated_bytes(&self) -> usize {
        let col_bytes = self
            .columns
            .iter()
            .map(|c| c.len() + std::mem::size_of::<String>())
            .sum::<usize>();
        let param_bytes = self
            .pattern_prop_params
            .iter()
            .map(|p| p.len() + std::mem::size_of::<Box<str>>())
            .sum::<usize>();
        std::mem::size_of::<Self>() + col_bytes + param_bytes + self.root.estimated_bytes()
    }

    /// See [`PhysicalOp::folds_through_the_store`].
    pub(crate) fn folds_through_the_store(&self) -> bool {
        self.root.folds_through_the_store()
    }
}
