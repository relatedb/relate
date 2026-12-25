//! Opt-in cached physical execution plan (ADR-0914).

mod compile;
mod exec;
#[cfg(test)]
mod grouped_count_tests;
mod plan;
#[cfg(test)]
mod tests;

pub use compile::try_compile_physical;
pub(crate) use exec::execute_physical_read;
pub use plan::PhysicalPlan;
