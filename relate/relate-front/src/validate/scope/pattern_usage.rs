//! The MATCH pattern-usage phase of the variable-type check: the variable
//! usages one MATCH introduces, collected before any type is committed, then
//! checked against earlier clauses and earlier usages of the same pattern
//! list. The type vocabulary ([`VarType`], [`reuse_error_kind`]) is the
//! parent's; this module owns the pattern walk and its conflict rules —
//! and, as the one home of that walk, the shared surface every other
//! consumer reads it through: [`bind_clause_var_infos`], the per-clause
//! kind fold the constraints walk's kind-tagged scope binds with (the
//! walk without the conflict rules, which stay this module's own).

use crate::ident_hash::IdentHashMap;
use relate_core::StaticArgKind;
use relate_error::{EngineError, ErrorKind};
use relate_model::HasSpan;
use relate_model::Spanned;
use relate_names::SmallName;
use relate_parser::{Clause, PatternElement, PatternPath};

use super::{reuse_error_kind, NameInfo, VarType};
use crate::ast::collect::clause_patterns;

/// The clause-level hook into the canonical kind classification: every
/// variable a pattern-bearing clause binds — through
/// [`clause_patterns`]'s one clause→pattern-list mapping — with the kind
/// its pattern position gives it (a node element's a Node, a
/// relationship element's a Relationship — var-length and
/// quantified-group alike — a path's own name a Path), folded into the
/// constraints carrier's entry map *together*: one entry per name, the
/// kind from the position — undecided (`None`) for the positions whose
/// shape the walk does not decide (a quantified group's subpath
/// variable binds a list of the sub-paths its group matched, a value
/// the planner binds as `Binding::List`, the SEARCH score variable's
/// shape; every name inside a quantified path pattern stays undecided,
/// its group variables' shapes unprobed) — never carrying: a pattern
/// never binds a VALUE constant. One fold over the one enumeration
/// ([`collect_pattern_usages`]), so presence and kind cannot come from
/// two walks. [`validate_match_patterns`]'s conflict rules stay this
/// module's own; the fold is the same walk, pure, for the passes that
/// consume the classification per clause. A clause with no pattern
/// binds nothing.
pub(crate) fn bind_clause_var_infos(
    clause: &Clause,
    entries: &mut IdentHashMap<SmallName, NameInfo>,
) -> Result<(), EngineError> {
    for_each_clause_usage(clause, &mut |usage| {
        let info = entries.entry(usage.name).or_default();
        if let Some(kind) = usage.var_type {
            info.kind = Some(kind);
        }
    })
}

/// The argument-kind fold over the same one pattern walk: every usage's
/// [`PatternUsage::arg_kind`] — the statically-typed builtin arguments'
/// view of the same positions, where a variable-length relationship's
/// variable binds the list of relationships it matched (live 2026.10.1:
/// `labels(r)` over `-[r*1..2]->` is `… but was List<Relationship>`) and
/// every name inside a quantified path pattern stays undecided (its
/// group variables' shapes are unprobed; an undecided kind is the
/// runtime's to answer). The conflict rules never read this fold; the
/// two payloads are collected by the one [`collect_pattern_usages`]
/// walk, so they cannot disagree about a position.
pub(crate) fn bind_clause_arg_kinds(
    clause: &Clause,
    kinds: &mut IdentHashMap<SmallName, StaticArgKind>,
) -> Result<(), EngineError> {
    for_each_clause_usage(clause, &mut |usage| {
        if let Some(kind) = usage.arg_kind {
            kinds.insert(usage.name, kind);
        }
    })
}

/// The one per-clause fold over the pattern walk: the clause's pattern
/// list through [`clause_patterns`]'s one clause→list mapping, every
/// usage of the one [`collect_pattern_usages`] walk handed to `visit`
/// in binding order — the per-clause kind folds
/// ([`bind_clause_var_infos`], [`bind_clause_arg_kinds`]) ride it, so
/// the guard and the walk are spelled once and the two payloads cannot
/// disagree about a position. A clause with no pattern binds nothing.
fn for_each_clause_usage(
    clause: &Clause,
    visit: &mut impl FnMut(PatternUsage),
) -> Result<(), EngineError> {
    let Some(patterns) = clause_patterns(clause) else {
        return Ok(());
    };
    for usage in collect_pattern_usages(patterns)? {
        visit(usage);
    }
    Ok(())
}

/// Validate match patterns for variable type conflicts.
///
/// Checks each pattern path in a MATCH clause. For each variable:
/// - Node positions => VarType::Node
/// - Relationship positions => VarType::Relationship
/// - Named path variables => VarType::Path
///
/// If a variable already has a different type, it's a conflict. An
/// undecided position (a quantified group's subpath variable) commits
/// nothing and conflicts with nothing — its shape is the runtime's.
pub(super) fn validate_match_patterns(
    patterns: &[Spanned<PatternPath>],
    entries: &mut IdentHashMap<SmallName, NameInfo>,
) -> Result<(), EngineError> {
    let usages = collect_pattern_usages(patterns)?;
    let decided = decided_usages(usages);
    check_usage_conflicts(&decided, entries)?;
    // Commit all new types.
    for (name, kind, _, _) in &decided {
        entries.entry(name.clone()).or_default().kind = Some(*kind);
    }
    Ok(())
}

/// The decided usages as plain `(name, type, varlen)` triples, in the
/// walk's binding order — the "is this usage decided?" question answered
/// once at the head, so the conflict checks and the commit below read
/// plain values instead of re-asking it per gate. An undecided usage (a
/// quantified group's subpath variable, every name inside a quantified
/// pattern) drops here: it commits nothing and conflicts with nothing,
/// so the filter is behaviour-preserving for both.
fn decided_usages(usages: Vec<PatternUsage>) -> Vec<DecidedUsage> {
    usages
        .into_iter()
        .filter_map(|usage| {
            let kind = usage.var_type?;
            Some((usage.name, kind, usage.is_varlen, usage.span))
        })
        .collect()
}

/// A decided usage: name, type, variable-length flag, and where the name was
/// written (ADR-0867).
type DecidedUsage = (SmallName, VarType, bool, Option<relate_model::Span>);

/// One variable usage a MATCH pattern introduces: the name, the type its
/// pattern position gives it (`None` the undecided positions — a
/// quantified group's subpath variable, every name inside a quantified
/// pattern), the argument-kind the same position gives the
/// statically-typed builtin arguments, and whether a variable-length
/// relationship bound it (the scalar→varlen rebinding exception
/// [`check_usage_conflicts`] honors).
struct PatternUsage {
    span: Option<relate_model::Span>,
    name: SmallName,
    var_type: Option<VarType>,
    arg_kind: Option<StaticArgKind>,
    is_varlen: bool,
}

/// Phase one: every variable usage this MATCH introduces, collected before
/// any type is committed — in binding order, a path's element variables
/// (nodes/relationships) before the path variable that names the whole
/// pattern, and a quantified path's inner elements as group variables
/// (the group-specific reuse rules are enforced on the lowered IR by the
/// planner's quantified-path binding, `GroupVariableReuse` in
/// `relate-planner`) with its subpath variable an undecided usage. A
/// nested quantified path is the typed `NestedQuantification` error here
/// (the parser rejects it, but a hand-built AST can still reach this
/// validator).
fn collect_pattern_usages(
    patterns: &[Spanned<PatternPath>],
) -> Result<Vec<PatternUsage>, EngineError> {
    let mut usages = Vec::new();
    for path in patterns {
        // Order matters for the reuse-keyed error kind in
        // `check_usage_conflicts`: a path's element variables are
        // considered bound BEFORE the path variable that names the whole
        // pattern. So in `p = (p)-[]-()` the node `p` is the original
        // binding and the path variable `p` is the reuse
        // (VariableAlreadyBound), while in `p = ()-[]-(), (p)` the path
        // variable is the original and the later node `(p)` is the reuse
        // (VariableTypeConflict) — matching clauses/match/Match1 scenario
        // 10 and Match6 scenario 23. Hence the path-variable push is
        // deferred to after this path's elements.
        for elem in &path.elements {
            collect_element_usages(elem, false, &mut usages)?;
        }

        // Path variable binds after its elements (see the ordering note above).
        // A named parenthesized subpath binds the same path value, so it is a
        // path usage too.
        for name in path.path_names() {
            usages.push(PatternUsage {
                span: path.span(),
                name: name.clone(),
                var_type: Some(VarType::Path),
                arg_kind: Some(StaticArgKind::Path),
                is_varlen: false,
            });
        }
    }
    Ok(usages)
}

/// The usages one pattern element contributes — the
/// element-to-`(name, type, arg kind, varlen)` mapping written once for
/// the top-level walk and a quantified path's inner walk alike: a
/// `qpp_inner` relationship is a group variable (CIP-28), never varlen,
/// its argument kind undecided, and a quantified path nested inside
/// another is the typed rejection above. A quantified group's own
/// subpath variable is an undecided usage — the one name the walk
/// yields with no kind, the list-of-subpaths shape the planner binds.
fn collect_element_usages(
    elem: &PatternElement,
    qpp_inner: bool,
    usages: &mut Vec<PatternUsage>,
) -> Result<(), EngineError> {
    match elem {
        PatternElement::Node(np) => {
            if let Some(var) = &np.variable {
                usages.push(PatternUsage {
                    span: np.variable_span.0,
                    name: var.clone(),
                    var_type: Some(VarType::Node),
                    // A quantified pattern's inner node name is a group
                    // variable whose shape is unprobed — undecided, like
                    // its inner relationships; only a top-level element's
                    // names carry the argument kinds.
                    arg_kind: if qpp_inner {
                        None
                    } else {
                        Some(StaticArgKind::Node)
                    },
                    is_varlen: false,
                });
            }
            Ok(())
        }
        PatternElement::Relationship(rp) => {
            if let Some(var) = &rp.variable {
                let is_varlen = !qpp_inner && rp.is_variable_length();
                // A variable-length relationship's variable binds the
                // list of relationships it matched (live 2026.10.1:
                // `labels(r)` over `-[r*1..2]->` is `… but was
                // List<Relationship>`); a quantified pattern's group
                // variable stays undecided.
                let arg_kind = if qpp_inner {
                    None
                } else if is_varlen {
                    Some(StaticArgKind::List(Some(Box::new(
                        StaticArgKind::Relationship,
                    ))))
                } else {
                    Some(StaticArgKind::Relationship)
                };
                usages.push(PatternUsage {
                    span: rp.variable_span.0,
                    name: var.clone(),
                    var_type: Some(VarType::Relationship),
                    arg_kind,
                    is_varlen,
                });
            }
            Ok(())
        }
        PatternElement::Quantified(_) if qpp_inner => {
            // The parser rejects nested QPPs, but a
            // hand-built AST can still reach this validator — return a
            // typed error, never abort (LABS-70).
            Err(EngineError::semantic(
                ErrorKind::SyntaxError,
                "NestedQuantification: quantified path patterns cannot be nested".to_string(),
            ))
        }
        PatternElement::Quantified(qpp) => {
            for inner in &qpp.elements {
                collect_element_usages(inner, true, usages)?;
            }
            // The group's own subpath variable: an undecided usage (the
            // list-of-subpaths shape), the one name the top-level walk
            // used to yield only through a second enumeration.
            if let Some(var) = &qpp.subpath_variable {
                usages.push(PatternUsage {
                    span: qpp.body_span.0,
                    name: var.clone(),
                    var_type: None,
                    arg_kind: None,
                    is_varlen: false,
                });
            }
            Ok(())
        }
    }
}

/// Phases two and three over the decided usages ([`decided_usages`]'
/// triples): the cross-clause check against types earlier clauses
/// established, then the within-MATCH check against earlier usages of
/// the same list — the current usage is the later one (the reuse), so
/// its type keys the error kind in both ([`reuse_error_kind`]). Every
/// usage here is decided; the undecided ones never reach it.
fn check_usage_conflicts(
    decided: &[DecidedUsage],
    entries: &IdentHashMap<SmallName, NameInfo>,
) -> Result<(), EngineError> {
    for (i, (var, new_type, is_varlen, at)) in decided.iter().enumerate() {
        // Check against already-established types from previous clauses
        if let Some(existing_type) = entries.get(var).and_then(|info| info.kind) {
            if existing_type != *new_type {
                // A Scalar variable from WITH can be rebound as a Relationship
                // in a variable-length pattern (e.g., WITH [r1, r2] AS rs ... [rs*])
                // because variable-length rel patterns accept list variables.
                let allowed = existing_type == VarType::Scalar
                    && *new_type == VarType::Relationship
                    && *is_varlen;
                if !allowed {
                    // Cross-clause reuse (Match6 21/22 vs Match1 7/8, Match2 9/10).
                    let kind = reuse_error_kind(*new_type);
                    return Err(EngineError::semantic(
                        kind,
                        format!(
                            "variable '{}' is already used as a {} but is used as a {} here",
                            var,
                            existing_type.name(),
                            new_type.name(),
                        ),
                    )
                    .located(*at));
                }
            }
        }

        // Check against EARLIER usages within the same MATCH clause: the
        // current usage is the later one (the reuse), so its type keys the
        // error kind — reused as a path is VariableAlreadyBound (Match6 23/24),
        // reused as a node/relationship is VariableTypeConflict (Match1 10).
        for (other, other_type, _, _) in &decided[..i] {
            if other == var && *other_type != *new_type {
                let kind = reuse_error_kind(*new_type);
                return Err(EngineError::semantic(
                    kind,
                    format!(
                        "variable '{}' is used as both a {} and a {} in the same pattern",
                        var,
                        new_type.name(),
                        other_type.name(),
                    ),
                )
                .located(*at));
            }
        }
    }
    Ok(())
}

/// The hand-built nested-quantified-path statement — the LABS-70
/// fixture, stated once for every pin that drives a pass directly with
/// the shape the parser refuses: a MATCH whose single pattern path's
/// only element is a quantified path pattern nested inside another. The
/// scope pass's typed-error pin and the statically-typed-argument
/// pass's no-abort pin both call it, so the two fixtures cannot drift.
#[cfg(test)]
pub(in crate::validate) fn nested_quantified_path_statement() -> relate_parser::Statement {
    use relate_parser::{
        MatchClause, MatchMode, PathQuantifier, PatternElement, PatternPath, QuantifiedPathPattern,
        Statement,
    };
    let nested_qpp = |elements: Vec<PatternElement>| {
        PatternElement::Quantified(relate_model::Spanned::synthetic(QuantifiedPathPattern {
            subpath_variable: None,
            body_span: Default::default(),
            elements,
            where_expr: None,
            quantifier: PathQuantifier { min: 1, max: None },
        }))
    };
    Statement {
        clauses: vec![relate_parser::Clause::Match(Spanned::synthetic(
            MatchClause {
                optional: false,
                match_mode: MatchMode::DifferentRelationships,
                using_scan: Vec::new(),
                using_index: Vec::new(),
                using_join: Vec::new(),
                pattern: vec![relate_model::Spanned::synthetic(PatternPath {
                    variable: None,
                    subpath_variable: None,
                    elements: vec![nested_qpp(vec![nested_qpp(vec![])])],
                    where_expr: None,
                    mode: None,
                    selector: None,
                    is_shortest_path_function: false,
                })],
                where_expr: None,
                search: None,
            },
        ))],
        ..Statement::default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::validate_variable_types;

    fn parse_and_validate(query: &str) -> Result<(), String> {
        let stmt = relate_parser::parse(query).map_err(|e| e.to_string())?;
        validate_variable_types(&stmt).map_err(|e| e.to_string())
    }

    #[test]
    fn test_rel_var_used_as_node_same_pattern() {
        // node↔relationship clash (no path) is VariableTypeConflict (Match1[7]).
        let result = parse_and_validate("MATCH ()-[r]-() MATCH (r) RETURN r");
        assert!(result.is_err(), "Expected VariableTypeConflict");
        assert!(result.unwrap_err().contains("VariableTypeConflict"));
    }

    #[test]
    fn test_rel_var_used_as_node_in_same_match() {
        let result = parse_and_validate("MATCH ()-[r]-(r) RETURN r");
        assert!(result.is_err(), "Expected VariableTypeConflict");
        assert!(result.unwrap_err().contains("VariableTypeConflict"));
    }

    #[test]
    fn test_path_var_used_as_node() {
        // Cross-clause: reusing a path variable AS A NODE keys on the new
        // (node) usage -> VariableTypeConflict (Match1[8]).
        let result = parse_and_validate("MATCH r = ()-[]-() MATCH (r) RETURN r");
        assert!(result.is_err(), "Expected VariableTypeConflict");
        assert!(result.unwrap_err().contains("VariableTypeConflict"));
    }

    #[test]
    fn test_path_var_used_as_node_same_pattern() {
        // The path variable `r` binds first, then the later `(r)` node reuses it
        // -> the reuse is a node -> VariableTypeConflict (Match1[10]).
        let result = parse_and_validate("MATCH r = ()-[]-(), (r) RETURN r");
        assert!(result.is_err(), "Expected VariableTypeConflict");
        assert!(result.unwrap_err().contains("VariableTypeConflict"));
    }

    #[test]
    fn test_node_then_path_same_pattern_is_already_bound() {
        // Node `p` binds first (element), then the path variable `p` reuses it
        // -> the reuse is a path -> VariableAlreadyBound (Match6[23]).
        let result = parse_and_validate("MATCH p = (p)-[]-() RETURN p");
        assert!(result.is_err(), "Expected VariableAlreadyBound");
        assert!(result.unwrap_err().contains("VariableAlreadyBound"));
    }

    #[test]
    fn test_scalar_used_as_node() {
        // scalar↔node clash (no path) is VariableTypeConflict.
        let result = parse_and_validate("WITH true AS n MATCH (n) RETURN n");
        assert!(result.is_err(), "Expected VariableTypeConflict");
        assert!(result.unwrap_err().contains("VariableTypeConflict"));
    }

    #[test]
    fn test_valid_node_reuse() {
        // Same variable used as node in multiple patterns — valid
        let result = parse_and_validate("MATCH (n) MATCH (n)-[]-() RETURN n");
        assert!(result.is_ok(), "Expected valid query: {result:?}");
    }
}
