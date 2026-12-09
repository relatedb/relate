//! The accumulators of the shortest-path aggregate fold: one [`ShortAcc`] per
//! aggregate item, fed a shortest path's row and multiplicity by
//! [`offer_accs`] (split from `fold.rs`, which owns the plan and the state).

use relate_core::{Result, Value};

use crate::ctx::ExecCtx;
use crate::distinct_set::DistinctSet;
use crate::eval::{eval, extreme_offer, Extreme};
use crate::row::Row;

use super::fold::ShortAggSpec;

pub(super) fn offer_accs(
    ctx: ExecCtx<'_>,
    eval_row: &Row,
    specs: &[ShortAggSpec],
    accs: &mut [ShortAcc],
    count: u128,
) -> Result<bool> {
    for (spec, acc) in specs.iter().zip(accs.iter_mut()) {
        let ok = match spec {
            ShortAggSpec::CountAlways => acc.offer_count(count),
            ShortAggSpec::CountNonNull(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_non_null(&val, count)
            }
            ShortAggSpec::CountDistinct(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_distinct(&val)?
            }
            ShortAggSpec::Extreme(_, expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_extreme(val);
                true
            }
            ShortAggSpec::Sum(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_sum(&val, count)
            }
            ShortAggSpec::Avg(expr) => {
                let val = eval(ctx.graph, eval_row, expr, ctx.params)?;
                acc.offer_avg(&val, count)
            }
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) enum ShortAcc {
    Count(u128),
    CountDistinct(DistinctSet),
    Extreme(Extreme, Option<Value>),
    Sum {
        int_sum: i128,
        float_sum: f64,
        is_float: bool,
    },
    Avg {
        sum: f64,
        count: u128,
    },
}

impl ShortAcc {
    pub(super) fn new(spec: &ShortAggSpec) -> Self {
        match spec {
            ShortAggSpec::CountAlways | ShortAggSpec::CountNonNull(_) => Self::Count(0),
            ShortAggSpec::CountDistinct(_) => Self::CountDistinct(DistinctSet::default()),
            ShortAggSpec::Extreme(kind, _) => Self::Extreme(*kind, None),
            ShortAggSpec::Sum(_) => Self::Sum {
                int_sum: 0,
                float_sum: 0.0,
                is_float: false,
            },
            ShortAggSpec::Avg(_) => Self::Avg { sum: 0.0, count: 0 },
        }
    }

    fn offer_count(&mut self, count: u128) -> bool {
        let Self::Count(total) = self else {
            unreachable!();
        };
        match total.checked_add(count) {
            Some(next) => {
                *total = next;
                true
            }
            None => false,
        }
    }

    fn offer_non_null(&mut self, val: &Value, count: u128) -> bool {
        if val.is_null() {
            return true;
        }
        self.offer_count(count)
    }

    fn offer_distinct(&mut self, val: &Value) -> Result<bool> {
        let Self::CountDistinct(set) = self else {
            unreachable!();
        };
        if !val.is_null() {
            set.insert_value(val)?;
        }
        Ok(true)
    }

    fn offer_extreme(&mut self, val: Value) {
        let Self::Extreme(kind, best) = self else {
            unreachable!();
        };
        extreme_offer(best, *kind, val, Value::order_by_cmp);
    }

    fn offer_sum(&mut self, val: &Value, count: u128) -> bool {
        let Self::Sum {
            int_sum,
            float_sum,
            is_float,
        } = self
        else {
            unreachable!();
        };
        match val {
            Value::Null => true,
            Value::Int(n) => {
                if *is_float {
                    *float_sum += (*n as f64) * (count as f64);
                    true
                } else {
                    let Ok(c) = i128::try_from(count) else {
                        return false;
                    };
                    let Some(prod) = i128::from(*n).checked_mul(c) else {
                        return false;
                    };
                    let Some(next) = int_sum.checked_add(prod) else {
                        return false;
                    };
                    *int_sum = next;
                    true
                }
            }
            Value::Float(f) => {
                if !*is_float {
                    *float_sum = *int_sum as f64;
                    *is_float = true;
                }
                *float_sum += f * (count as f64);
                true
            }
            _ => false,
        }
    }

    fn offer_avg(&mut self, val: &Value, count: u128) -> bool {
        let Self::Avg { sum, count: n } = self else {
            unreachable!();
        };
        match val {
            Value::Null => true,
            Value::Int(v) => {
                *sum += (*v as f64) * (count as f64);
                match n.checked_add(count) {
                    Some(next) => {
                        *n = next;
                        true
                    }
                    None => false,
                }
            }
            Value::Float(f) => {
                *sum += f * (count as f64);
                match n.checked_add(count) {
                    Some(next) => {
                        *n = next;
                        true
                    }
                    None => false,
                }
            }
            _ => false,
        }
    }

    pub(super) fn finish(self) -> Option<Value> {
        match self {
            Self::Count(total) => i64::try_from(total).ok().map(Value::Int),
            Self::CountDistinct(set) => i64::try_from(set.len()).ok().map(Value::Int),
            Self::Extreme(_, best) => Some(best.unwrap_or(Value::Null)),
            Self::Sum {
                int_sum,
                float_sum,
                is_float,
            } => {
                if is_float {
                    Some(Value::Float(float_sum))
                } else {
                    i64::try_from(int_sum).ok().map(Value::Int)
                }
            }
            Self::Avg { sum, count } => {
                if count == 0 {
                    Some(Value::Null)
                } else {
                    Some(Value::Float(sum / (count as f64)))
                }
            }
        }
    }
}
