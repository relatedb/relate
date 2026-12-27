//! The cross-surface parity gate's shared kit (ADR-1054): the normalized
//! value and outcome, the typed comparison, the scenario set and the
//! reference file. Each surface's runner (in that surface's own tests)
//! maps its documented response to an [`Outcome`] and calls [`compare`].

mod known;
mod outcome;
mod scenario;
mod val;

pub use known::{judge, Known, Missing, KNOWN_DIVERGENCES};
pub use outcome::{
    compare, counters_from_wire, notification_codes, Counters, Divergence, Failure, Field, Outcome,
    Rows, Surface, ABSENT,
};
pub use scenario::{
    check_reference, data_dir, load_reference, load_scenarios, reference_for, Scenario,
    REGENERATE_ENV,
};
pub use val::Val;
