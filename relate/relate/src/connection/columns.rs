//! The result-header naming policy: the authored-column restore for
//! auto-parameterized results — the one unit that re-spells columns the
//! compiled plan named as auto-extraction placeholders, substituting each
//! placeholder with its authored spelling (ADR-0718). The spelling pairs
//! ride the normalization's own channels, so the naming path runs no
//! parse; the trigger conjuncts and the substitution's own safety rules
//! live with the one substitution, `relate_parser::substitute_auto_parameters`.

use relate_planner::LogicalPlan;

/// Result columns of an auto-parameterized plan name the placeholder
/// (`$__AUTO_INT_0__`). The authored spelling is the substitution's
/// answer (ADR-0718): each placeholder in the column text becomes the
/// source text the normalization extracted it from (`RETURN 1` stays
/// `1`).
///
/// The restore runs only when auto-parameters were extracted
/// (`!spellings.is_empty()`) and the plan actually references an
/// auto-parameter (`plan_references_auto_parameter`), preventing
/// substitution on a user-authored column name that merely looks like a
/// placeholder. Columns that do not carry a placeholder keep their
/// spelling.
pub(super) fn restore_authored_column_names(
    logical: &LogicalPlan,
    columns: &mut [String],
    spellings: &[relate_parser::AuthoredSpelling],
) {
    if !restores_auto_parameters(logical, spellings) {
        return;
    }
    for column in columns.iter_mut() {
        if let Some(substituted) = authored_spelling(column, spellings) {
            *column = substituted;
        }
    }
}

/// The authored spellings a streamed statement announces in place of the
/// plan's placeholder names (ADR-0663, ADR-0682): the restore above
/// applied to the planned output names, one entry per planned column
/// (`Some` where the spelling changed). `None` when no column is
/// renamed — the streamed `Columns` event and the result header then
/// spell the same names.
pub(super) fn authored_renames(
    logical: &LogicalPlan,
    spellings: &[relate_parser::AuthoredSpelling],
) -> Option<Vec<Option<String>>> {
    if !restores_auto_parameters(logical, spellings) {
        return None;
    }
    let renames: Vec<Option<String>> = relate_planner::plan_output_names_expect(logical)
        .into_iter()
        .map(|original| {
            authored_spelling(&original, spellings).filter(|renamed| *renamed != original)
        })
        .collect();
    renames.iter().any(Option::is_some).then_some(renames)
}

fn restores_auto_parameters(
    logical: &LogicalPlan,
    spellings: &[relate_parser::AuthoredSpelling],
) -> bool {
    !spellings.is_empty() && relate_planner::plan_references_auto_parameter(logical)
}

fn authored_spelling(
    column: &str,
    spellings: &[relate_parser::AuthoredSpelling],
) -> Option<String> {
    relate_parser::column_carries_auto_parameter(column)
        .then(|| relate_parser::substitute_auto_parameters(column, spellings))
}
