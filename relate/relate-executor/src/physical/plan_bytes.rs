//! The physical operators' plan-cache byte estimate (ADR-0687, ADR-0914),
//! one arm per operator, kept beside the operator table so the file that
//! defines the operators stays within the source-size budget.

use super::plan::{
    GroupOrderCol, NearestTie, OrderedWindow, PageBound, PhysicalAgg, PhysicalExpr, PhysicalOp,
};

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
                Self::NodeIndexMultiSeek {
                    label,
                    key,
                    lookup,
                    budget,
                    ..
                } => label.len() + key.len() + lookup.estimated_bytes() + budget.estimated_bytes(),
                Self::NodeScan { label, .. } => label.as_ref().map_or(0, |l| l.len()),
                Self::PointNearestScan {
                    label,
                    key,
                    tie,
                    seek_hint,
                    ..
                } => {
                    let origin_bytes = std::mem::size_of::<Box<relate_ir::Expr>>()
                        + std::mem::size_of::<relate_ir::Expr>();
                    label.len()
                        + key.len()
                        + origin_bytes
                        + match tie {
                            NearestTie::NodeId => 0,
                            NearestTie::Prop(k) => k.0.with_str(|text| text.len()),
                        }
                        + seek_hint
                            .as_ref()
                            .map_or(0, |(k, l)| k.len() + l.estimated_bytes())
                }
                Self::Filter {
                    input, predicate, ..
                } => input.estimated_bytes() + predicate.estimated_bytes(),
                Self::Project { input, items, .. } => {
                    input.estimated_bytes()
                        + items.iter().map(|it| it.estimated_bytes()).sum::<usize>()
                        + items.len() * std::mem::size_of::<PhysicalExpr>()
                }
                Self::Limit {
                    input, skip, limit, ..
                } => {
                    input.estimated_bytes()
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
                Self::OrderedIndexScan {
                    label, key, window, ..
                }
                | Self::DistinctKeyScan {
                    label, key, window, ..
                } => {
                    label.len()
                        + key.len()
                        + window.as_deref().map_or(0, OrderedWindow::estimated_bytes)
                }
                Self::Distinct { input, key, .. } => {
                    input.estimated_bytes() + key.0.with_str(str::len)
                }
                Self::Concat { arms } => arms
                    .iter()
                    .map(|arm| arm.estimated_bytes() + std::mem::size_of::<PhysicalOp>())
                    .sum::<usize>(),
                Self::FilterExpr {
                    input, bindings, ..
                } => {
                    input.estimated_bytes()
                        + bindings
                            .iter()
                            .map(|(b, _)| b.len() + std::mem::size_of::<(Box<str>, u16)>())
                            .sum::<usize>()
                }
                Self::TopK {
                    input,
                    key,
                    skip,
                    limit,
                    ..
                } => {
                    input.estimated_bytes()
                        + key.0.with_str(str::len)
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
                Self::ChooseAccess {
                    preferred,
                    fallback,
                } => preferred.estimated_bytes() + fallback.estimated_bytes(),
                Self::SlotLimit { input, .. } => input.estimated_bytes(),
                Self::Aggregate { input, aggs, .. } => {
                    input.estimated_bytes()
                        + aggs.iter().map(PhysicalAgg::estimated_bytes).sum::<usize>()
                }
                Self::IndexFolds {
                    label,
                    key,
                    folds,
                    window,
                } => {
                    label.len()
                        + key.len()
                        + folds.len() * std::mem::size_of::<crate::graph::PropFold>()
                        + window.as_deref().map_or(0, OrderedWindow::estimated_bytes)
                }
                Self::IndexGroupCount {
                    label,
                    key,
                    order,
                    skip,
                    limit,
                    ..
                } => {
                    label.len()
                        + key.len()
                        + order.len() * std::mem::size_of::<GroupOrderCol>()
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
                Self::GroupCount {
                    input,
                    key,
                    order,
                    skip,
                    limit,
                    ..
                } => {
                    input.estimated_bytes()
                        + key.0.with_str(str::len)
                        + order.len() * std::mem::size_of::<GroupOrderCol>()
                        + skip.estimated_bytes()
                        + limit.as_ref().map_or(0, PageBound::estimated_bytes)
                }
            }
    }
}
