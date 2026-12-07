use super::*;

/// Lower `cypher`, run the MATCH rewrite, and return the first pattern
/// node's flat label list plus the WHERE clause that survived.
fn rewritten(cypher: &str) -> (Vec<String>, Option<Expr>) {
    let (_, labels, where_clause) = rewritten_with_label_expr(cypher);
    (labels, where_clause)
}

/// The same rewrite, also surfacing the node's complete label
/// expression (typed) — the disjunction fold's target, compared
/// against constructed values so the suite pins the lowered value,
/// never its `Debug` render.
fn rewritten_with_label_expr(cypher: &str) -> (Option<LabelExpr>, Vec<String>, Option<Expr>) {
    let mut query = relate_front::parse_and_lower(cypher).unwrap();
    rewrite_part(&mut query.parts[0].clauses, &crate::NoPatternStats);
    let Clause::Match {
        patterns,
        where_clause,
        ..
    } = &query.parts[0].clauses[0]
    else {
        panic!("{cypher}: expected MATCH");
    };
    let node = &patterns[0].nodes[0];
    // The test helper owns String lists; labels render once.
    (
        node.label_expr.clone(),
        node.label_names()
            .map(|label| label.to_string())
            .collect::<Vec<_>>(),
        where_clause.clone(),
    )
}

/// The typed-assertion kit: the expression's own constructors build
/// the expected values, `Label`/`Not`/`Or` spelled once so every
/// comparison reads the shape it pins.
fn label(name: &str) -> LabelExpr {
    LabelExpr::Label(name.into())
}

fn not(inner: LabelExpr) -> LabelExpr {
    LabelExpr::Not(Box::new(inner))
}

fn disjunction(names: &[&str]) -> LabelExpr {
    LabelExpr::Or(names.iter().map(|n| label(n)).collect())
}

#[test]
fn static_label_conjunction_folds_into_the_pattern() {
    let (labels, where_clause) = rewritten("MATCH (n:A) WHERE n:B RETURN n");
    assert_eq!(labels, vec!["A".to_string(), "B".to_string()]);
    assert!(where_clause.is_none());
}

/// A negation or disjunction anywhere in the label expression makes it
/// unfoldable: folding `(A&B)&!(B&C)` to `{A, B}` and dropping the
/// predicate made it match `(:A:B:C)` as well (TCK
/// LabelExpressionAcceptance / IsLabeledPredicateAcceptance
/// `(A&B)&!(B&C)`).
#[test]
fn non_conjunctive_label_expression_is_not_folded() {
    for cypher in [
        "MATCH (n) WHERE n:(A&B)&!(B&C) RETURN n",
        "MATCH (n) WHERE n:(A&B)&!(C) RETURN n",
        "MATCH (n) WHERE n:(A|B)&!(C) RETURN n",
        "MATCH (n) WHERE n:!(A) RETURN n",
    ] {
        let (labels, where_clause) = rewritten(cypher);
        assert!(labels.is_empty(), "{cypher}");
        assert!(where_clause.is_some(), "{cypher}");
    }
}

/// Folding a conjunct into a pattern that already carries a
/// disjunction keeps that disjunction in place: the fold conjoins
/// onto the requirement's `And` spine, so `MATCH (n:A|B) WHERE n:C`
/// composes to `C AND (A|B)` — the canonical LABS-1083 arm shape,
/// the plain leaf landing immediately before the spine's `Or` — with
/// `C` the retained base a seek keys on. Rebuilding the expression
/// from the folded names alone is the older bug (a narrow to `(:C)`);
/// declining the whole fold was its first fix, the spine rebuild
/// the current one.
#[test]
fn fold_keeps_the_patterns_own_label_expression() {
    let (label_expr, labels, where_clause) =
        rewritten_with_label_expr("MATCH (n:A|B) WHERE n:C RETURN n");
    assert_eq!(
        label_expr,
        LabelExpr::conjunction([label("C"), disjunction(&["A", "B"])])
    );
    assert_eq!(labels, vec!["C".to_string()]);
    assert!(where_clause.is_none());
}

/// Folding a conjunct into a mixed requirement keeps the residual
/// verbatim: `MATCH (n:Cell&!Symbol) WHERE n:Foo` conjoins `Foo`
/// onto the spine beside the negation, the retained base grows to
/// `Cell, Foo`, and the per-candidate check still evaluates the
/// whole expression — the dropped-negation shape
/// (`(A&B)&!(B&C)` narrowed to `{A, B}`) this rebuild cannot
/// re-commit.
#[test]
fn fold_onto_a_mixed_requirement_keeps_the_residual() {
    let (label_expr, labels, where_clause) =
        rewritten_with_label_expr("MATCH (n:Cell&!Symbol) WHERE n:Foo RETURN n");
    assert_eq!(
        label_expr,
        LabelExpr::conjunction([label("Cell"), not(label("Symbol")), label("Foo")])
    );
    assert_eq!(labels, vec!["Cell".to_string(), "Foo".to_string()]);
    assert!(where_clause.is_none());
}

/// A folded label or disjunct the mixed requirement's base already
/// carries is entailed — every matching node has it — so the
/// predicate folds away with the requirement untouched, never
/// duplicated onto the spine.
#[test]
fn entailed_fold_onto_a_mixed_requirement_changes_nothing() {
    for cypher in [
        "MATCH (n:Cell&!Symbol) WHERE n:Cell RETURN n",
        "MATCH (n:Cell&!Symbol) WHERE n:Cell OR n:Foo RETURN n",
    ] {
        let (label_expr, labels, where_clause) = rewritten_with_label_expr(cypher);
        assert_eq!(
            label_expr,
            LabelExpr::conjunction([label("Cell"), not(label("Symbol"))]),
            "{cypher}: the requirement stands"
        );
        assert_eq!(labels, vec!["Cell".to_string()], "{cypher}");
        assert!(where_clause.is_none(), "{cypher}");
    }
}

/// The disjunction fold composes onto a mixed requirement the same
/// way: the `Or` joins the spine beside the negation and the
/// retained base keeps its narrowing names.
#[test]
fn disjunction_fold_onto_a_mixed_requirement_keeps_the_residual() {
    let (label_expr, labels, where_clause) =
        rewritten_with_label_expr("MATCH (n:Cell&!Symbol) WHERE n:Foo OR n:Bar RETURN n");
    assert_eq!(
        label_expr,
        LabelExpr::conjunction([
            label("Cell"),
            not(label("Symbol")),
            disjunction(&["Foo", "Bar"])
        ])
    );
    assert_eq!(labels, vec!["Cell".to_string()]);
    assert!(where_clause.is_none());
}

/// The variables of each MATCH clause's surviving WHERE, in clause
/// order — the push-down's observable placement.
fn clause_where_vars(cypher: &str) -> Vec<Option<HashSet<String>>> {
    let mut query = relate_front::parse_and_lower(cypher).unwrap();
    rewrite_part(&mut query.parts[0].clauses, &crate::NoPatternStats);
    query.parts[0]
        .clauses
        .iter()
        .map(|clause| match clause {
            Clause::Match { where_clause, .. } => where_clause.as_ref().map(|expr| {
                let mut vars = HashSet::new();
                relate_ir::expr_vars(expr, &mut vars);
                vars
            }),
            _ => None,
        })
        .collect()
}

/// A predicate moved to the earlier clause applies where its variables
/// become available — observable for `shortestPath()`, whose search
/// must choose the path against a predicate on it. A conjunct that also
/// reads its own clause's variables stays.
#[test]
fn match_where_conjuncts_move_to_the_earliest_clause_that_binds_them() {
    let clauses = clause_where_vars("MATCH (a) MATCH (b) WHERE a.x > 1 AND b.y > 2 RETURN a, b");
    assert_eq!(
        clauses,
        vec![
            Some(HashSet::from(["a".to_string()])),
            Some(HashSet::from(["b".to_string()])),
            None, // the RETURN clause
        ]
    );
}

/// An `OPTIONAL MATCH`'s WHERE belongs to the optional match, not to
/// the joined rows, so nothing is pushed across it.
#[test]
fn match_where_push_down_stops_at_optional_match() {
    let clauses = clause_where_vars("MATCH (a) OPTIONAL MATCH (b) WHERE a.x > 1 RETURN a, b");
    assert_eq!(clauses[0], None);
    assert!(clauses[1].is_some());
}

/// A static label disjunction on an introduced, unbound variable folds
/// into the pattern node's label expression — the keyed-OR shape
/// (`(p:Model OR p:Source) AND p.id = $d`) stops being a plain WHERE
/// filter and becomes a pattern-carried label set the seek arm can
/// serve from per-label indexes.
#[test]
fn static_label_disjunction_folds_into_the_label_expression() {
    let (label_expr, labels, where_clause) =
        rewritten_with_label_expr("MATCH (p) WHERE (p:Model OR p:Source) AND p.id = $d RETURN p");
    assert_eq!(label_expr, Some(disjunction(&["Model", "Source"])));
    assert!(
        labels.is_empty(),
        "a disjunction is not a conjunction label: {labels:?}"
    );
    assert!(
        where_clause.is_none(),
        "the label predicate folded out of the WHERE clause"
    );
}

/// The node's own labels conjoin with the folded disjunction:
/// `MATCH (p:C) WHERE p:A OR p:B` is `C AND (A|B)`, never `(C|A|B)`.
#[test]
fn folded_disjunction_conjoins_with_the_patterns_own_labels() {
    let (label_expr, labels, where_clause) =
        rewritten_with_label_expr("MATCH (p:C) WHERE p:A OR p:B RETURN p");
    assert_eq!(
        label_expr,
        LabelExpr::conjunction([label("C"), disjunction(&["A", "B"])])
    );
    assert_eq!(labels, vec!["C".to_string()]);
    assert!(where_clause.is_none());
}

/// The fold is conjunct-order-independent (LABS-1083 review): a
/// label conjunct beside a label disjunction composes into the same
/// `And([C, Or([A, B])])` whether it reads before or after the
/// `Or` — folded after, the conjunction must still land in the
/// node, or the scan loses the `:C` narrowing.
#[test]
fn the_fold_is_conjunct_order_independent() {
    for cypher in [
        "MATCH (p) WHERE (p:A OR p:B) AND p:C RETURN p",
        "MATCH (p) WHERE p:C AND (p:A OR p:B) RETURN p",
    ] {
        let (label_expr, labels, where_clause) = rewritten_with_label_expr(cypher);
        assert_eq!(
            label_expr,
            LabelExpr::conjunction([label("C"), disjunction(&["A", "B"])]),
            "{cypher}: both orders compose the same shape"
        );
        assert_eq!(labels, vec!["C".to_string()], "{cypher}");
        assert!(where_clause.is_none(), "{cypher}");
    }
}

/// One entailed disjunct makes the whole `Or` always true under the
/// node's own labels: `MATCH (p:C) WHERE p:C OR p:D` matches every
/// `:C` node, so the predicate folds away entirely — never narrowed
/// to `:C:D`. Both spellings pin the fold-away.
#[test]
fn any_entailed_disjunction_folds_to_nothing() {
    for cypher in [
        "MATCH (p:C) WHERE p:C OR p:D RETURN p",
        "MATCH (p:C) WHERE p:C OR p:C RETURN p",
    ] {
        let (label_expr, labels, where_clause) = rewritten_with_label_expr(cypher);
        assert_eq!(
            label_expr,
            Some(label("C")),
            "{cypher}: the pattern's own label expression stands"
        );
        assert_eq!(labels, vec!["C".to_string()], "{cypher}");
        assert!(where_clause.is_none(), "{cypher}");
    }
}

/// Mixed And/Or label trees do not fold (DNF flattening is not
/// attempted); the predicate stays in the WHERE clause.
#[test]
fn mixed_and_or_label_expression_is_not_folded() {
    let (label_expr, _, where_clause) =
        rewritten_with_label_expr("MATCH (p) WHERE (p:A OR (p:B AND p:C)) AND p.id = $d RETURN p");
    assert!(label_expr.is_none());
    assert!(where_clause.is_some());
}

/// A second disjunction never folds onto a requirement that already
/// carries one (REL8-2704 review): `WHERE (p:A OR p:B) AND (p:C OR
/// p:D)` folding both conjuncts composes `And([Or([A, B]),
/// Or([C, D])])` — a DNF the arm classifier
/// (`static_disjunction_arms`) declines — losing the first fold's
/// per-arm serve. The fold declines instead: the statement's first
/// disjunction conjunct folds (the node's expression carries exactly
/// one `Or`, whichever spelling the statement gives it), the other
/// stays in the WHERE clause.
#[test]
fn a_second_disjunction_declines_the_fold_and_stays_in_the_where() {
    for (cypher, folded, kept) in [
        (
            "MATCH (p) WHERE (p:A OR p:B) AND (p:C OR p:D) RETURN p",
            ("A", "B"),
            ("C", "D"),
        ),
        (
            "MATCH (p) WHERE (p:C OR p:D) AND (p:A OR p:B) RETURN p",
            ("C", "D"),
            ("A", "B"),
        ),
    ] {
        let (label_expr, labels, where_clause) = rewritten_with_label_expr(cypher);
        assert_eq!(
            label_expr,
            Some(disjunction(&[folded.0, folded.1])),
            "{cypher}: the statement's first disjunction folds, exactly one Or"
        );
        assert!(labels.is_empty(), "{cypher}: a bare Or keys no population");
        let kept_expr = where_clause
            .unwrap_or_else(|| panic!("{cypher}: the other conjunct stays in the WHERE"));
        let kept_debug = format!("{kept_expr:?}");
        for name in [kept.0, kept.1] {
            assert!(
                kept_debug.contains(&format!("Label({name})")),
                "{cypher}: the kept conjunct still names :{name}"
            );
        }
        for name in [folded.0, folded.1] {
            assert!(
                !kept_debug.contains(&format!("Label({name})")),
                "{cypher}: the folded conjunct left the WHERE, :{name} with it"
            );
        }
    }
}
