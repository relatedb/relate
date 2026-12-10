//! The catalog/admin clause family's parameter references (REL8-1843):
//! the IR's `Clause::Catalog` retains the parser clause, and the IR
//! walk treats it as a leaf, so a parameter that appears only inside a
//! catalog/admin clause was invisible to the planner's ADR-0308
//! predicate (the admission gate and the 01N60 notice both read it).
//! [`catalog_parameter_names`] is the family's answer: every parameter
//! the clause references, from its expression slots (a `WHERE`, the
//! `SKIP`/`LIMIT`/`ORDER BY` page stages, the `SHOW/TERMINATE
//! TRANSACTIONS` id lists, the `OPTIONS` map values) and the
//! `OPTIONS $param` name form (a name, not an expression). The clause
//! match is exhaustive — a new parser variant is a compile error here,
//! so a consumer cannot drift from the parser shape.

use super::expr_children::ExprEdge;
use super::{Clause, Expr, ExprKind, OptionsForm, PageStage, Statement};

/// Every parameter name `clause` references (`$name`), each once, in
/// the order of first appearance: the clause's expression slots walked
/// for `Parameter` leaves, plus the `OPTIONS $param` name form. A
/// non-catalog clause answers empty — the IR's own clauses carry their
/// expressions; only the retained parser clause of `Clause::Catalog`
/// needs this walk.
pub fn catalog_parameter_names(clause: &Clause) -> Vec<&str> {
    let mut names: Vec<&str> = Vec::new();
    if is_catalog_clause(clause) {
        clause_parameter_names(clause_expression_slots(clause), &mut names);
    }
    names
}

/// Whether the clause is a catalog/admin one — the variant set the
/// lowering routes to the IR's `Clause::Catalog` leaf, derived (never
/// hand-set per arm): everything not in the ordinary, IR-lowered set.
/// A new parser variant fails the exhaustive slots match below and
/// answers catalog-leaning here until the author places it.
fn is_catalog_clause(clause: &Clause) -> bool {
    use super::Clause as C;
    !matches!(
        clause,
        C::Match(_)
            | C::Create(_)
            | C::Merge(_)
            | C::Delete(_)
            | C::Set(_)
            | C::Remove(_)
            | C::Return(_)
            | C::With(_)
            | C::Unwind(_)
            | C::Foreach(_)
            | C::LoadCSV(_)
            | C::CallSubquery(_)
            | C::CallProcedure(_)
            | C::Use(_)
            | C::Finish(_)
            | C::StandaloneOrderBy(_)
            | C::Conditional(_)
    )
}

/// One clause's parameters into the deduped list: the expression slots
/// walked for `Parameter` leaves, then the `OPTIONS` forms (a literal
/// map's values are expressions; the `$param` form is a name).
fn clause_parameter_names<'a>(slots: ClauseSlots<'a>, names: &mut Vec<&'a str>) {
    for expr in slots.exprs {
        walk_parameter_names(expr, names);
    }
    for name in slots.names {
        push_name(names, name);
    }
}

/// One clause's slots: the catalog family's own expressions (the IR's
/// `Catalog` leaf) plus the ordinary clauses' slots the catalog walk
/// meets inside a nested subquery (projections, a WHERE, an UNWIND
/// source). The match is exhaustive over [`Clause`]: a new parser
/// variant fails compilation here. The `OPTIONS` forms are partitioned
/// at the boundary: a literal map's values are expressions, the
/// `$param` form a name — neither consumer matches `OptionsForm`.
struct ClauseSlots<'a> {
    exprs: Vec<&'a Expr>,
    names: Vec<&'a str>,
}

fn clause_expression_slots(clause: &Clause) -> ClauseSlots<'_> {
    use super::Clause as C;
    // The Show-family slot list is one shape: the YIELD WHERE plus the
    // page stages' expressions.
    fn show_clause<'a>(where_expr: Option<&'a Expr>, stages: &'a [PageStage]) -> ClauseSlots<'a> {
        let mut exprs: Vec<&Expr> = Vec::new();
        if let Some(e) = where_expr {
            exprs.push(e);
        }
        for stage in stages {
            match stage {
                PageStage::OrderBy(items) => exprs.extend(items.iter().map(|i| &i.expr)),
                PageStage::Skip(e) | PageStage::Limit(e) => exprs.push(e),
            }
        }
        ClauseSlots {
            exprs,
            names: Vec::new(),
        }
    }
    // The OptionsForm partition, hoisted once: a literal map's values
    // are expressions, the $param form a name.
    fn options_slots(forms: Vec<&OptionsForm>) -> (Vec<&Expr>, Vec<&str>) {
        let mut exprs = Vec::new();
        let mut names = Vec::new();
        for form in forms {
            match form {
                OptionsForm::Literal(entries) => {
                    exprs.extend(entries.iter().map(|(_, value)| value));
                }
                OptionsForm::Parameter(name) => names.push(name.as_str()),
                OptionsForm::Absent => {}
            }
        }
        (exprs, names)
    }
    let empty = || ClauseSlots {
        exprs: Vec::new(),
        names: Vec::new(),
    };
    match clause {
        C::ShowDatabases(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowIndexes(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowConstraints(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowFunctions(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowProcedures(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowRoles(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowServers(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowUsers(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowSettings(c) => {
            let mut slots = show_clause(c.where_expr.as_ref(), &c.stages);
            if let Some(e) = &c.names {
                slots.exprs.push(e);
            }
            slots
        }
        C::ShowTransactions(c) => {
            // The id list precedes the YIELD in source order.
            let mut slots = show_clause(c.where_expr.as_ref(), &c.stages);
            slots.exprs.splice(0..0, c.ids.iter());
            slots
        }
        C::TerminateTransactions(c) => ClauseSlots {
            exprs: c.ids.iter().collect(),
            names: Vec::new(),
        },
        C::ShowCurrentGraphType(c) => show_clause(c.where_expr.as_ref(), &c.stages),
        C::ShowGraphType(_) => empty(),
        C::CreateGraphType(c) => {
            let (exprs, names) = options_slots(c.body.constraint_options());
            ClauseSlots { exprs, names }
        }
        // An inline body's constraint specs carry their OPTIONS; a named
        // reference is a name.
        C::AlterCurrentGraphType(c) => {
            let (exprs, names) = options_slots(match &c.node.target {
                super::AlterCurrentGraphTypeTarget::Body(body) => body.constraint_options(),
                super::AlterCurrentGraphTypeTarget::Named(_) => Vec::new(),
            });
            ClauseSlots { exprs, names }
        }
        C::AlterDatabase(_) | C::DropConstraint(_) => empty(),
        C::CreateConstraint(c) => {
            let (exprs, names) = options_slots(vec![&c.options]);
            ClauseSlots { exprs, names }
        }
        C::CreateIndex(c) => {
            let (exprs, names) = options_slots(vec![&c.options]);
            ClauseSlots { exprs, names }
        }
        C::DropIndex(_) => empty(),
        // The ordinary clauses' own expression slots — the subset the
        // catalog walk meets only inside a nested subquery.
        C::With(c) => {
            let c = &c.node;
            ClauseSlots {
                exprs: c
                    .items
                    .iter()
                    .map(|i| &i.expr)
                    .chain(c.where_expr.iter())
                    .chain(c.order_by.iter().map(|i| &i.expr))
                    .chain(c.skip.iter())
                    .chain(c.limit.iter())
                    .collect(),
                names: Vec::new(),
            }
        }
        C::Return(c) => {
            let c = &c.node;
            ClauseSlots {
                exprs: c
                    .items
                    .iter()
                    .map(|i| &i.expr)
                    .chain(c.order_by.iter().map(|i| &i.expr))
                    .chain(c.skip.iter())
                    .chain(c.limit.iter())
                    .collect(),
                names: Vec::new(),
            }
        }
        C::Unwind(c) => ClauseSlots {
            exprs: vec![&c.node.expr],
            names: Vec::new(),
        },
        C::Match(c) => {
            // The pattern slots precede the clause's own WHERE.
            let mut exprs: Vec<&Expr> = Vec::new();
            for path in &c.node.pattern {
                super::pattern_exprs(&path.node, &mut exprs);
            }
            exprs.extend(c.node.where_expr.iter());
            ClauseSlots {
                exprs,
                names: Vec::new(),
            }
        }
        // The remaining ordinary clauses carry no parameter-bearing
        // slots this walk reads (patterns are the IR walk's; a nested
        // statement is the subquery edge's).
        C::Create(_)
        | C::Merge(_)
        | C::Delete(_)
        | C::Set(_)
        | C::Remove(_)
        | C::Foreach(_)
        | C::LoadCSV(_)
        | C::CallSubquery(_)
        | C::CallProcedure(_)
        | C::Use(_)
        | C::Finish(_)
        | C::StandaloneOrderBy(_)
        | C::Conditional(_) => empty(),
    }
}

/// The `Parameter` leaves of one expression, in source order, through
/// the parser's own edge table ([`Expr::try_for_each_edge`]). A nested
/// statement's clauses are walked with the same split
/// ([`walk_statement_parameters`]).
fn walk_parameter_names<'a>(expr: &'a Expr, names: &mut Vec<&'a str>) {
    // Visit order is source order: the edge table's children arrive in
    // source order; the stack reverses them, so push reversed.
    let mut stack: Vec<&Expr> = vec![expr];
    while let Some(e) = stack.pop() {
        if let ExprKind::Parameter(name) = &e.kind {
            push_name(names, name);
        }
        let mut children: Vec<&Expr> = Vec::new();
        let mut subqueries: Vec<&Statement> = Vec::new();
        e.try_for_each_edge(|edge| {
            match edge {
                ExprEdge::Expr(child) => children.push(child),
                ExprEdge::Subquery(statement) => subqueries.push(statement),
                ExprEdge::Pattern(path) => {
                    let mut pattern_slots = Vec::new();
                    super::pattern_exprs(&path.node, &mut pattern_slots);
                    for e in pattern_slots {
                        stack.push(e);
                    }
                }
                ExprEdge::Label(_) => {}
            }
            Ok::<(), std::convert::Infallible>(())
        })
        .expect("infallible");
        for child in children.into_iter().rev() {
            stack.push(child);
        }
        for statement in subqueries {
            walk_statement_parameters(statement, names);
        }
    }
}

/// A nested statement's parameters: each clause's slots — the
/// parser-level read the IR walk cannot reach inside a retained catalog
/// clause.
fn walk_statement_parameters<'a>(statement: &'a Statement, names: &mut Vec<&'a str>) {
    // The whole statement shape: VALUE definitions, the clauses, a UNION
    // part, NEXT stages.
    for def in statement.all_value_defs() {
        for binding in &def.bindings {
            walk_parameter_names(&binding.expr, names);
        }
    }
    for clause in &statement.clauses {
        clause_parameter_names(clause_expression_slots(clause), names);
    }
    if let Some(union) = &statement.union {
        walk_statement_parameters(&union.statement, names);
    }
    if let Some(next) = &statement.next {
        walk_statement_parameters(next, names);
    }
}

/// One name into the deduped list.
fn push_name<'a>(names: &mut Vec<&'a str>, name: &'a str) {
    if !names.contains(&name) {
        names.push(name);
    }
}

#[cfg(test)]
mod tests {
    use super::catalog_parameter_names;
    use crate::parse;

    fn names(cypher: &str) -> Vec<String> {
        let statement = parse(cypher).unwrap();
        statement
            .clauses
            .iter()
            .flat_map(|c| catalog_parameter_names(c).into_iter().map(str::to_string))
            .collect()
    }

    #[test]
    fn a_yield_where_parameter_is_found() {
        assert_eq!(
            names("SHOW DATABASES YIELD name WHERE name = $p"),
            vec!["p"]
        );
    }

    #[test]
    fn the_page_stage_and_id_list_parameters_are_found() {
        assert_eq!(
            names("SHOW TRANSACTIONS $a YIELD name SKIP $b LIMIT $c"),
            vec!["a", "b", "c"]
        );
        assert_eq!(names("TERMINATE TRANSACTIONS $t"), vec!["t"]);
    }

    #[test]
    fn the_options_parameter_and_map_values_are_found() {
        assert_eq!(
            names("CREATE INDEX i FOR (n:L) ON (n.x) OPTIONS $p"),
            vec!["p"]
        );
        assert_eq!(
            names("CREATE CONSTRAINT c FOR (n:L) REQUIRE n.x IS UNIQUE OPTIONS {indexConfig: $q}"),
            vec!["q"]
        );
    }

    #[test]
    fn an_alter_body_options_parameter_is_found() {
        assert_eq!(
            names("ALTER CURRENT GRAPH TYPE ADD { CONSTRAINT c FOR (n:L) REQUIRE n.x IS UNIQUE OPTIONS $p }"),
            vec!["p"]
        );
    }

    #[test]
    fn an_ordinary_clause_answers_empty() {
        assert!(names("MATCH (n) WHERE n.x = $p RETURN n").is_empty());
    }

    #[test]
    fn first_appearance_is_source_order() {
        // Two parameters in one WHERE, left to right.
        assert_eq!(
            names("SHOW DATABASES YIELD name WHERE name = $a OR name = $b"),
            vec!["a", "b"]
        );
    }

    #[test]
    fn a_value_definition_parameter_in_a_subquery_is_found() {
        assert_eq!(
            names("SHOW DATABASES YIELD name WHERE EXISTS { VALUE x = $p MATCH (n) WHERE n.name = x RETURN n } RETURN name"),
            vec!["p"]
        );
    }

    #[test]
    fn a_pattern_payload_parameter_in_a_subquery_is_found() {
        assert_eq!(
            names(
                "SHOW DATABASES YIELD name WHERE EXISTS { MATCH (n {x: $p}) RETURN n } RETURN name"
            ),
            vec!["p"]
        );
        // The element predicate (CIP-17/18) and the $param whole-map form.
        assert_eq!(
            names(
                "SHOW DATABASES YIELD name WHERE EXISTS { MATCH (n WHERE n.x = $p) RETURN n } RETURN name"
            ),
            vec!["p"]
        );
        assert_eq!(
            names("SHOW DATABASES YIELD name WHERE EXISTS { MATCH (n $p) RETURN n } RETURN name"),
            vec!["p"]
        );
    }

    #[test]
    fn a_page_stage_parameter_in_a_subquery_is_found() {
        assert_eq!(
            names(
                "SHOW DATABASES YIELD name WHERE EXISTS { MATCH (n) RETURN n SKIP $p } RETURN name"
            ),
            vec!["p"]
        );
    }

    #[test]
    fn a_nested_subquery_parameter_is_found() {
        assert_eq!(
            names("SHOW DATABASES YIELD name WHERE EXISTS { MATCH (n) WHERE n.x = $p RETURN n } RETURN name"),
            vec!["p"]
        );
    }
}
