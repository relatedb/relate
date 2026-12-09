//! The columnar scan's chunk constructor (ADR-0734 point 3): one batch of
//! node ids grown into one typed [`Column`] from the source's decoded row
//! groups, with the zone unioned from the same groups' file statistics. One
//! pass resolves every id to its `(part, group)` and row; the gather then
//! reads the decoded typed buffers directly, never a typed -> `Value` ->
//! typed round trip.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{NodeId, Result, Value};

use crate::exec::chunk::{Column, ColumnZone};

use super::super::row_group::GroupZone;
use super::{group_in, ColumnSource};

/// One decoded group column with the `(out_row, group_row)` positions the
/// batch places from it.
type Gathered = (Arc<Column>, Vec<(usize, usize)>);

impl ColumnSource {
    /// The columnar scan's chunk constructor (ADR-0734 point 3): one typed
    /// [`Column`] for a batch `ids` in order, gathered from the decoded group
    /// columns, with the zone unioned from the touched groups' file statistics
    /// instead of folded over the gathered buffer. `Ok(None)` when the source
    /// cannot answer the whole batch (an id it does not hold, or a part where
    /// `key` is residual), so the caller builds the column from the compact
    /// records; a decode failure is the typed error it is.
    pub(in crate::graph::vortex_store) fn chunk_column(
        &self,
        ids: &[NodeId],
        key: &str,
    ) -> Result<Option<Column>> {
        let parts = self.snapshot();
        // One walk over the batch: each id resolves to its touched group
        // once, and that bucket later finds the row from the group's cached
        // id list.
        let mut buckets: BTreeMap<(usize, usize), Vec<(usize, NodeId)>> = BTreeMap::new();
        for (index, &id) in ids.iter().enumerate() {
            let Some(group) = group_in(&parts.tables, id) else {
                return Ok(None);
            };
            buckets.entry(group).or_default().push((index, id));
        }
        let mut gathered: Vec<Gathered> = Vec::with_capacity(buckets.len());
        let mut zones: Vec<GroupZone> = Vec::with_capacity(buckets.len());
        for ((part, group), members) in buckets {
            let Some(column) = self.column_in(&parts, part, key, group)? else {
                return Ok(None);
            };
            let group_ids = self.group_id_list(&parts, part, group)?;
            let mut positions = Vec::with_capacity(members.len());
            for (index, id) in members {
                let Ok(row) = group_ids.binary_search(&id) else {
                    return Ok(None);
                };
                positions.push((index, row));
            }
            if let Some(zone) = self.zone_in(&parts, part, key, group)? {
                zones.push(zone);
            }
            gathered.push((column, positions));
        }
        let sources: Vec<(&Column, &[(usize, usize)])> = gathered
            .iter()
            .map(|(column, positions)| (column.as_ref(), positions.as_slice()))
            .collect();
        Ok(Some(Column::gather_parts(
            ids.len(),
            &sources,
            union_zones(&zones),
        )))
    }
}

/// The zone the touched groups describe, from their own statistics: the null
/// counts summed and the non-null bounds unioned. Bounds that do not order
/// against each other (a key of two kinds across parts) void to none, the
/// same no-estimate rule the fold keeps.
fn union_zones(zones: &[GroupZone]) -> ColumnZone {
    let mut null_count = 0u64;
    let mut min: Option<Value> = None;
    let mut max: Option<Value> = None;
    let mut ordered = true;
    for zone in zones {
        null_count = null_count.saturating_add(zone.null_count);
        if let (Some(low), Some(high)) = (zone.min.clone(), zone.max.clone()) {
            min = Some(match min {
                None => low,
                Some(current) => match current.compare(&low) {
                    Some(Ordering::Greater) => low,
                    Some(_) => current,
                    None => {
                        ordered = false;
                        current
                    }
                },
            });
            max = Some(match max {
                None => high,
                Some(current) => match current.compare(&high) {
                    Some(Ordering::Less) => high,
                    Some(_) => current,
                    None => {
                        ordered = false;
                        current
                    }
                },
            });
        }
    }
    if ordered {
        ColumnZone::from_stats(null_count, min, max)
    } else {
        ColumnZone::from_stats(null_count, None, None)
    }
}
