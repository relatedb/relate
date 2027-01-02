//! Opt-in cached physical execution plan (ADR-0914).

mod compile;
mod compile_agg;
mod compile_distinct;
mod compile_in;
mod compile_ordered;
mod exec;
mod exec_agg;
mod exec_nearest;
mod plan;
mod plan_bytes;
#[cfg(test)]
mod point_nearest_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_agg;
#[cfg(test)]
mod tests_distinct;
#[cfg(test)]
mod tests_multiseek;
#[cfg(test)]
mod tests_ordered;

/// The shared test planner for the graphless operator tests: parse and lower,
/// then plan with an empty statistics probe.
#[cfg(test)]
fn plan_query(cypher: &str) -> relate_planner::LogicalPlan {
    let q = relate_front::parse_and_lower(cypher).expect("parse and lower");
    relate_planner::plan(q, &mut |_| false).expect("plan")
}

pub use compile::try_compile_physical;
pub(crate) use exec::{execute_physical_read, PhysicalTerminal};
pub use plan::PhysicalPlan;
