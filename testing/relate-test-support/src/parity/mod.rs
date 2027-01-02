//! The cross-surface parity gate's shared kit (ADR-1054): the normalized
//! value and outcome, the typed comparison, the scenario set and the
//! reference file. Each surface's runner (in that surface's own tests)
//! maps its documented response to an [`Outcome`] and calls [`compare`].

#[cfg(feature = "bolt")]
mod bolt;
mod capability;
mod known;
mod outcome;
#[cfg(feature = "rust_api")]
mod rust_api;
mod scenario;
mod strings;
mod strings_judge;
mod val;

#[cfg(feature = "bolt")]
pub use bolt::{records_to_rows, val_from_pack};
pub use capability::{not_carried, NotCarried, NOT_CARRIED};
pub use known::{excusing_ticket, judge, Known, Missing, KNOWN_DIVERGENCES};
pub use outcome::{
    compare, counters_from_wire, notification_codes, Counters, Divergence, Failure, Field, Outcome,
    Rows, Surface, ABSENT,
};
#[cfg(feature = "rust_api")]
pub use rust_api::{rust_answer, rust_answers, rust_value};
pub use scenario::{
    check_reference, data_dir, load_reference, load_scenarios, reference_for, Scenario,
    REGENERATE_ENV,
};
pub use strings::{load_string_cases, Answer, Expected, Input, StringCase, WireInput, INPUT_TOKEN};
pub use strings_judge::{divergences, judge_strings, undecided_summary, SurfaceAnswers};
pub use val::Val;
