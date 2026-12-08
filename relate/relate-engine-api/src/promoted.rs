//! The property-key statistics a graph may hand the checkpoint writer
//! (ADR-0802): what the promoted-column choice of a shard file reads.

use std::collections::BTreeMap;

use relate_core::Value;

/// The scalar value shapes a property column can carry, the shape a graph's
/// statistics classify values by. Every other value has no scalar shape; the
/// writer's own walk classifies with its richer column type (promoted
/// vectors included), through the same fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlatShape {
    Bool,
    Int,
    Float,
    Str,
}

impl FlatShape {
    /// The scalar value-to-shape mapping. `None`: any other value (list, map,
    /// temporal, vector, ...) or `Null`, which statistics treat as absent.
    pub fn of_value(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(_) => Some(Self::Bool),
            Value::Int(_) => Some(Self::Int),
            Value::Float(_) => Some(Self::Float),
            Value::String(_) => Some(Self::Str),
            _ => None,
        }
    }
}

/// What one key's values look like over a set of rows: one flat shape, or
/// mixed (two flat shapes, or a value with none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyShape<S = FlatShape> {
    Flat(S),
    Mixed,
}

impl<S: Copy + PartialEq> KeyShape<S> {
    /// This shape after one more non-null value of the key, classified as
    /// `seen` (`None`: no column shape).
    pub(crate) fn after(self, seen: Option<S>) -> Self {
        match (self, seen) {
            (Self::Flat(have), Some(seen)) if have == seen => self,
            _ => Self::Mixed,
        }
    }

    /// The shape of the union of two row sets.
    pub fn union(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Mixed
        }
    }

    /// The shape of a key first seen with a value classified as `seen`.
    pub(crate) fn first(seen: Option<S>) -> Self {
        seen.map_or(Self::Mixed, Self::Flat)
    }
}

/// Whether `value` counts toward its key's statistics. A null is the
/// column's own absent value: it neither counts toward presence nor blocks
/// promotion of the typed rows. The one home of that rule, for the writer's
/// row walk and every graph that keeps its own statistics.
pub fn counts_toward_stats(value: &Value) -> bool {
    !value.is_null()
}

/// One key over a row set: the rows holding a non-null value, and their
/// shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyStat<S = FlatShape> {
    pub present: u64,
    pub shape: KeyShape<S>,
}

impl<S: Copy + PartialEq> KeyStat<S> {
    /// The statistic of a key first met with a counted value classified as
    /// `seen`.
    pub fn first(seen: Option<S>) -> Self {
        Self {
            present: 1,
            shape: KeyShape::first(seen),
        }
    }

    /// Fold one more counted value of the key, classified as `seen`, into
    /// this statistic.
    pub fn add(&mut self, seen: Option<S>) {
        self.present += 1;
        self.shape = self.shape.after(seen);
    }
}

/// The inputs of the promoted-column choice (ADR-0534) over a row set: the
/// rows counted and each key's [`KeyStat`], by key name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromotedStats<S = FlatShape> {
    pub rows: u64,
    pub keys: BTreeMap<String, KeyStat<S>>,
}

impl<S> Default for PromotedStats<S> {
    fn default() -> Self {
        Self {
            rows: 0,
            keys: BTreeMap::new(),
        }
    }
}

impl<S: Copy + PartialEq> PromotedStats<S> {
    /// Fold one row's `props` in: the row, and each counted value,
    /// classified by `classify` (a graph's scalar shapes, or the writer's own
    /// column type, so a value it promotes is seen as such).
    pub fn observe_row<'a>(
        &mut self,
        props: impl IntoIterator<Item = (&'a String, &'a Value)>,
        mut classify: impl FnMut(&Value) -> Option<S>,
    ) {
        self.rows += 1;
        for (key, value) in props {
            if !counts_toward_stats(value) {
                continue;
            }
            let seen = classify(value);
            match self.keys.get_mut(key.as_str()) {
                Some(stat) => stat.add(seen),
                None => {
                    self.keys.insert(key.clone(), KeyStat::first(seen));
                }
            }
        }
    }
}
