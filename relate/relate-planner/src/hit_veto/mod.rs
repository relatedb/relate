//! The plan-cache hit veto's value-dependent classes (ADR-0651's ledger;
//! the facade's admission calls [`plan_has_bound_value_dependent_site`]
//! on every cache hit): the classes of statement validity that turn on
//! the parameter *values* in a way the template text does not capture, so
//! a hit under different values must fall to an uncached compile — which
//! re-derives the class under those parameters and reports the compile
//! error itself. Five classes, one classifier each, all run under the
//! one installed auto-literal guard:
//!
//! - the bound float/integer site (LABS-1120): a slice bound or list
//!   index the original literal rejects at plan time;
//! - the UNWIND/FOR element binding (REL8-2618): an alias whose source
//!   values classify its elements, reaching a position whose answer
//!   flips with the classification — a map-read, a rejected-kinds
//!   builtin, a var-length relationship reuse;
//! - the typed-builtin argument (REL8-2835): a call argument relate-core's
//!   static input table refuses under the values — the argument itself a
//!   parameter, or a variable whose kind the values decide;
//! - the list-subscript read (ADR-0789): an index or slice over a list
//!   whose uniform element kind the values decide (a comprehension, a
//!   `tail()` call or a map-literal key read as the base included),
//!   anywhere but as a terminal `RETURN` item — the cold compile types
//!   the read;
//! - the `||` operand verdict (ADR-0919): a concatenation node whose
//!   operand kinds the values decide — a parameter either side, or a
//!   pair the pin model cannot judge with a parameter riding it.
//!
//! The pinned-scope classes read ONE pinned-scope walk ([`collect_value_pins`]):
//! one pass over the plan's VALUE definitions and clauses collecting
//! every alias whose kind the values decide, each pin carrying its
//! payload derivations — the
//! [`Binding`](crate::binding::Binding) the property-access and rejected-kinds rules pin, the
//! [`StaticArgKind`] the typed-builtin-argument rule pins, and a map
//! literal's per-entry kinds (the front's `MapEntries` payload on the
//! scope-payload seam, mirrored so a constant-key read on an alias
//! resolves) — so the name-scoped models cannot drift
//! (F-1-3/F-1-4/F-1-5's consolidation: the payload policies differ on
//! purpose, recorded at the derivations). The scalar placeholders are
//! typed in the template key
//! itself (`$__AUTO_INT_0__`), and a call-argument literal never
//! extracts, so the surviving value-decided shapes are exactly a LIST
//! placeholder's elements, a caller's own parameters, and the aliases
//! projected from either — and, through the shared operator table
//! (relate-core's, the one both the front's operand typing and this
//! module's pin-model fold read), a constant expression over any of
//! them, and, through [`pinned_arg_kinds`]'s base-resolution arms, the
//! elements a comprehension or `tail()` returns and the entry a
//! map-literal key read resolves. Each pin also carries the binding event's
//! provenance — an UNWIND/FOR source rides a WITH/LET pass-through
//! whole, so the var-length reuse gate reads a projected alias exactly
//! as it reads the UNWIND alias — and a re-bind with no decided fact
//! pins nothing, so an earlier decided pin is never masked: the
//! push-only dialect of the front's clear-on-undecided rule.
//!
//! The whole pass — walk and classifiers alike — runs under one
//! comprehension-fold budget (`fold::CompFoldBudget`): a comprehension
//! folds its projection exactly once whatever its domain's candidate
//! count, and a pass whose comprehensions exceed the cap vets — the
//! safe direction — so no nested-comprehension statement can make the
//! veto superlinear.
//!
//! A user parameter never resolves as an auto literal, so the common
//! parameterized UNWIND keeps its hits. Matching is name-scoped, not
//! scope-scoped: the pins are one flat list over every part, stage and
//! nested body, and a same-spelled alias in a sibling scope collides. A
//! collision over-vetoes into an uncached compile (a wasted compile, the
//! safe direction); an under-veto would serve a plan the cold compile
//! rejects, which is the bug this gate exists to prevent.

use std::collections::{BTreeMap, HashSet};

use relate_core::{concat_pair, ConcatOperand, ConcatPair, StaticArgKind, Value};
use relate_ir::{BinaryOp, Expr};
use relate_names::SmallName;

use crate::plan::{plan_any_expr, plan_terminal_return_exprs, LogicalPlan};

mod fold;
mod walk;

use fold::{pinned_arg_kinds, CompFoldBudget};
use walk::{collect_value_pins, PinSource, Pins, ValuePin};

/// One veto pass's comprehension-fold cap — the workload bound
/// [`CompFoldBudget`] charges against, sized two orders above any
/// realistic statement's comprehension count (the parser's own nesting
/// cap already dwarfs it); a statement past the cap takes the safe
/// direction and keeps compiling uncached.
pub(super) const COMP_FOLD_LIMIT: u32 = 256;

/// Structural summary of the hit-veto site classes a [`LogicalPlan`] contains.
///
/// Computed once at compile/re-plan time in a single [`crate::plan::walk_plan`]
/// pass and stored on the plan-cache entry so [`plan_has_bound_value_dependent_site_with_sites`]
/// runs only the classifiers whose site class actually appears in the plan
/// (and returns `false` immediately with zero walks when `is_empty()`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HitVetoSites {
    /// Plan has `UNWIND`, `WITH`, or `VALUE` definitions that can pin aliases.
    has_pins: bool,
    /// Plan has `Subscript` or `Slice` expressions (float-index / list-subscript veto).
    has_subscript: bool,
    /// Plan has `Function` calls (typed-builtin argument veto).
    has_function: bool,
    /// Plan has `ListComp` expressions (comprehension fold budget).
    has_list_comp: bool,
    /// Plan has `||` concatenation nodes (concat operand veto).
    has_concat: bool,
}

impl HitVetoSites {
    /// Scan `plan` once for every site class the hit-veto classifiers inspect.
    ///
    /// A top-level terminal `Clause::Return` in a single-stage plan exports to
    /// nothing and produces only inert pins; any `Clause::Return` inside a
    /// nested body (e.g. `CALL { RETURN … }`, `WHEN … THEN { RETURN … }`) or in
    /// a multi-stage (`NEXT`) plan marks `has_pins = true` so exported alias
    /// pins are never skipped.
    pub fn scan(plan: &LogicalPlan) -> Self {
        let mut stages = plan.stages();
        let first_stage = stages.next();
        let mut has_clause_pins = stages.next().is_some();
        let terminal_returns: Vec<*const relate_ir::Clause> = if has_clause_pins {
            Vec::new()
        } else {
            first_stage
                .into_iter()
                .flat_map(|stage| stage.parts.iter())
                .filter_map(|part| {
                    part.clauses
                        .last()
                        .filter(|c| matches!(c, relate_ir::Clause::Return { .. }))
                        .map(|c| c as *const relate_ir::Clause)
                })
                .collect()
        };
        let mut has_binding_pins = false;
        let mut has_subscript = false;
        let mut has_function = false;
        let mut has_list_comp = false;
        let mut has_concat = false;
        crate::plan::walk_plan(
            plan,
            &mut |clause| match clause {
                relate_ir::Clause::Unwind { .. } | relate_ir::Clause::With { .. } => {
                    has_clause_pins = true;
                }
                relate_ir::Clause::Return { .. } => {
                    let ptr = clause as *const relate_ir::Clause;
                    if !terminal_returns.contains(&ptr) {
                        has_clause_pins = true;
                    }
                }
                _ => {}
            },
            &mut |expr| match expr {
                Expr::Subscript { .. } | Expr::Slice { .. } => has_subscript = true,
                Expr::Function { .. } => has_function = true,
                Expr::ListComp { .. } => has_list_comp = true,
                Expr::Binary {
                    op: BinaryOp::Concat,
                    ..
                } => has_concat = true,
                _ => {}
            },
            &mut |_| {
                has_binding_pins = true;
            },
        );
        Self {
            has_pins: has_clause_pins || has_binding_pins,
            has_subscript,
            has_function,
            has_list_comp,
            has_concat,
        }
    }

    /// Whether `plan` carries no hit-veto candidate sites at all —
    /// exactly the all-clear default, so the empty test cannot drift
    /// from the field set.
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

/// Convenience wrapper for callers without a precomputed [`HitVetoSites`]
/// summary: scans `plan` once and delegates to
/// [`plan_has_bound_value_dependent_site_with_sites`].
pub fn plan_has_bound_value_dependent_site(
    plan: &LogicalPlan,
    params: &BTreeMap<String, Value>,
) -> bool {
    plan_has_bound_value_dependent_site_with_sites(plan, HitVetoSites::scan(plan), params)
}

/// Whether `plan`'s validity turns on the parameter values in a way the
/// template text does not capture, using the precomputed [`HitVetoSites`]
/// summary from the plan-cache entry so plans with no candidate sites return
/// `false` in one branch without walking the plan. A hit answering `true` is
/// vetoed into an uncached compile, which re-derives the class under these
/// parameters and reports the compile error itself. A pass whose comprehension
/// budget spends itself vetoes the same way (`fold::CompFoldBudget`).
pub fn plan_has_bound_value_dependent_site_with_sites(
    plan: &LogicalPlan,
    sites: HitVetoSites,
    params: &BTreeMap<String, Value>,
) -> bool {
    if sites.is_empty() {
        return false;
    }
    let _auto = relate_core::AutoLiteralGuard::install(params);
    let mut budget = CompFoldBudget::new(COMP_FOLD_LIMIT);
    let pins = collect_value_pins(plan, params, &mut budget);
    (sites.has_subscript && plan_has_bound_float_integer_site(plan))
        || (sites.has_pins && plan_has_bound_unwind_element_access(plan, &pins))
        || (sites.has_function && plan_has_bound_typed_argument(plan, &pins, params, &mut budget))
        || (sites.has_subscript && plan_has_bound_list_subscript(plan, &pins, params, &mut budget))
        || (sites.has_concat && plan_has_bound_concat_operand(plan, &pins, params, &mut budget))
        || budget.is_exhausted()
}

/// Whether `plan` reads a list whose element kind the values decide
/// through a subscript (an index or a slice) anywhere but as a whole
/// item of the statement's terminal `RETURN` (ADR-0789): the cold
/// compile types such a read wherever it feeds a further expression — an
/// operator, a predicate, a call, a projected alias — so `[1][5] * 2`
/// and `['a'][5] * 2` share a template whose verdicts differ, and a hit
/// answering no error at runtime (an out-of-range index, no rows) would
/// never reach the type-error retry. A terminal item is only output, so
/// a literal-subscript projection (`RETURN [10, 20, 30][1]`) keeps its
/// hits, as does a caller's list parameter (the parameter typing carries
/// no element kind). The terminal exemption is
/// [`crate::plan::plan_terminal_return_exprs`]' canonical final-stage
/// derivation, precomputed once as a typed identity set — the walk's
/// predicate answers membership directly, never a re-derivation or a
/// per-expression scan of the item list.
fn plan_has_bound_list_subscript(
    plan: &LogicalPlan,
    pins: &Pins,
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
) -> bool {
    let terminal_items: HashSet<*const Expr> = plan_terminal_return_exprs(plan)
        .into_iter()
        .map(|expr| expr as *const Expr)
        .collect();
    plan_any_expr(plan, &mut |expr| {
        bound_list_subscript(expr, &pins.pins, params, budget)
            && !terminal_items.contains(&(expr as *const Expr))
    })
}

/// Whether `expr` subscripts a list whose uniform element kind the
/// values decide: the ROOT of its subscript chain (`l[0..1][0]` reads
/// `l`, stripped once) carries a decorated list in its pinned kinds (a
/// `head()`/`last()` root through the pin model's element return) — or,
/// where the chain's first read is a map-literal key read (both
/// spellings, inline and alias-carried — the entries payload), the
/// node's own base does, the one base whose entry kinds the chain's
/// root never sees. A placeholder, a pinned alias, a comprehension's or
/// `tail()`'s elements reach the same test as the chain's root through
/// [`pinned_arg_kinds`]'s base-resolution arms (the front's derived-type
/// fold mirrored).
fn bound_list_subscript(
    expr: &Expr,
    pins: &[ValuePin],
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
) -> bool {
    let (Expr::Subscript { expr: base, .. } | Expr::Slice { expr: base, .. }) = expr else {
        return false;
    };
    // The chain's root, stripped once: `l[0..1][0]` reads `l` — the
    // intermediate Slice and Subscript nodes decline in the pin model,
    // so the root's pinned kinds decide the chain (a `head()`/`last()`
    // root through the pin model's element return).
    let mut root: &Expr = base;
    while let Expr::Subscript { expr: next, .. } | Expr::Slice { expr: next, .. } = root {
        root = next;
    }
    let root_decides = pinned_arg_kinds(root, pins, params, budget)
        .iter()
        .any(|kind| matches!(kind, StaticArgKind::List(Some(_))));
    // The node's own base decides only where the chain continues past
    // it — the base is itself a read node (a subscript, a slice, or the
    // `.k` property spelling) whose resolution is the map-literal key
    // read's entry kinds (both spellings, inline and alias-carried —
    // the entries payload), which the root's own walk never reaches. A
    // single subscript's base IS the root, already judged above. A base
    // resolving to a MAP entry decides too: the whole map literal is
    // one template placeholder whatever its entries, so a read that
    // chains THROUGH a map-valued entry reaches inner values the
    // template text does not capture — a nested read
    // (`{k: {j: [1]}}['k']['j'][0]`, both spellings) vetoes exactly as
    // the one-level list entry does, never serving a hit the cold
    // compile rejects (the class this gate exists for).
    root_decides
        || (matches!(
            &**base,
            Expr::Subscript { .. } | Expr::Slice { .. } | Expr::Property { .. }
        ) && pinned_arg_kinds(base, pins, params, budget)
            .iter()
            .any(|kind| matches!(kind, StaticArgKind::List(Some(_)) | StaticArgKind::Map)))
}

/// Whether `plan`'s `||` nodes carry a verdict the parameter values
/// decide: the scoped `||` operand rule (relate-front's `static_concat`)
/// re-derives per compile over bindings and caller parameters, so a
/// template hit whose parameters would flip that verdict must re-compile
/// — the same admission shape the typed-builtin-argument veto holds. The
/// mirror resolves each operand through the pin model's candidate set
/// ([`pinned_arg_kinds`]: a placeholder, a caller parameter, a literal,
/// a pin-derived alias, a call's declared return), with one extension —
/// an unresolved property read marks the property value domain, the
/// front model's row a property operand carries. A left the model
/// cannot resolve at all may still be decided at cold compile (a
/// pattern-bound entity the pin walk never pins), so wherever a
/// parameter rides such a pair the hit takes the safe direction and
/// re-compiles.
fn plan_has_bound_concat_operand(
    plan: &LogicalPlan,
    pins: &Pins,
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
) -> bool {
    plan_any_expr(plan, &mut |expr| {
        bound_concat_operand(expr, &pins.pins, params, budget)
    })
}

/// One `||` operand's mirror resolution: the pin model's decided
/// candidate kinds, a property read's value domain, or nothing —
/// relate-core's [`ConcatOperand`] classification, the same shape the
/// front rule resolves to.
fn concat_mirror(
    expr: &Expr,
    pins: &[ValuePin],
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
) -> ConcatOperand {
    let kinds = pinned_arg_kinds(expr, pins, params, budget);
    if !kinds.is_empty() {
        return ConcatOperand::Decided(kinds);
    }
    // A property read the fold did not resolve (the map-literal key
    // reads did): the property value domain — the front rule's row for
    // a property operand, whether or not the model could see its base.
    match expr {
        Expr::Property { .. } => ConcatOperand::Property,
        _ => ConcatOperand::Undecided,
    }
}

/// One `||` node's mirrored verdict: relate-core's one pair rule over
/// the same operand classification the front rule reads, so the mirror
/// and the cold compile cannot disagree about a row. A LEFT the pin
/// model cannot resolve may still be decided at cold compile (a
/// pattern-bound entity the pin walk never pins), so a parameter
/// riding such a pair could flip the verdict and the hit re-compiles —
/// the same forced re-compile the off-signature and narrowed
/// rejections produce. An unresolved RIGHT never flips a verdict (the
/// cold rule leaves undecided rights to the runtime whatever the
/// values), so it carries no safe-direction check.
fn bound_concat_operand(
    expr: &Expr,
    pins: &[ValuePin],
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
) -> bool {
    let Expr::Binary {
        op: BinaryOp::Concat,
        left,
        right,
    } = expr
    else {
        return false;
    };
    // Each arm states one reason for a re-compile: an unresolved left
    // the mirror cannot see (a pattern binding the pin walk never pins)
    // beside a right the values could decide — a parameter in the
    // pair's own text, or one reaching an operand through a value-decided
    // pin (the right's own safe-direction check: the pair rule leaves an
    // unresolved right to the runtime, while a right that resolves
    // through the hit's values flips the verdict); or the pair rule's
    // rejection under the hit's candidate kinds.
    match concat_mirror(left, pins, params, budget) {
        ConcatOperand::Undecided => {
            crate::expr_check::mentions_parameter(expr) || right_mentions_value_pin(right, pins)
        }
        left => matches!(
            concat_pair(&left, &concat_mirror(right, pins, params, budget)),
            ConcatPair::Rejects { .. }
        ),
    }
}

/// Whether an operand's resolution reads a pin the hit's values decided
/// — the pinned-alias route a parameter takes when the pair's own text
/// spells only variable names: the cold compile judges the left the
/// mirror cannot see against that value-decided right, so the verdict
/// flips with the values and the hit re-compiles. The value-decided
/// question is [`ValuePin::kind_is_value_decided`], the one projection
/// beside the payloads that carry it.
fn right_mentions_value_pin(operand: &Expr, pins: &[ValuePin]) -> bool {
    operand.any(&mut |expr| {
        let Expr::Variable(name) = expr else {
            return false;
        };
        ValuePin::pins_named(pins, name).any(|pin| pin.kind_is_value_decided())
    })
}

/// Whether executing `plan` with these parameters would accept a float
/// where the original literal is rejected at plan time (a slice bound or
/// a list index). Runs under the caller's auto-literal guard
/// ([`plan_has_bound_value_dependent_site`]).
fn plan_has_bound_float_integer_site(plan: &LogicalPlan) -> bool {
    plan_any_expr(plan, &mut |expr| {
        crate::literal::float_integer_site(expr).is_some()
    })
}

/// Whether ANY pin for `name` pins a statically non-map kind — the
/// name-scoped read the map-read arm's rejection test uses: a
/// projected scalar or list, a pinned UNWIND/FOR element — a kind with
/// no properties to read, so the read's verdict flips with the values.
/// A projected map literal's `Map` binding is not one: its constant-key
/// reads resolve the entry (the map-key-read class's own), so the
/// property rules stay the runtime's.
fn any_non_map_pin(pins: &[ValuePin], name: &SmallName) -> bool {
    ValuePin::pins_named(pins, name).any(|pin| pin.binding.is_statically_non_map())
}

/// Whether `plan` holds an UNWIND/FOR whose verdict turns on the source
/// values in a way the template text does not capture: a pinned alias —
/// WITH/LET pass-throughs included — reaches a position whose answer
/// flips with the classification:
/// - a map-read ([`crate::expr_check::map_read_operand`]) or a builtin
///   whose rejected-kinds row refuses the kind
///   ([`crate::expr_check::call_rejects_first_arg`]): reject when the
///   elements pin a non-map kind, admit otherwise (`UNWIND [] AS t
///   RETURN t.x` and `UNWIND [1] AS t RETURN t.x` share one template);
/// - a var-length relationship reuse (the `plain_kind` gate in
///   `crate::pattern`): admits only a list kind, so a map-valued source
///   rejects where a list-valued one planned.
///
/// Reads the one pinned-scope walk's [`Binding`](crate::binding::Binding)
/// payload ([`collect_value_pins`]); the typed-builtin-argument rule
/// reads the same walk's `StaticArgKind` payload
/// ([`plan_has_bound_typed_argument`]).
fn plan_has_bound_unwind_element_access(plan: &LogicalPlan, pins: &Pins) -> bool {
    let pinned = &pins.pins;
    if pinned.is_empty() {
        return false;
    }
    // A var-length reuse of a list-sourced alias flips with the verdict:
    // veto unless the current values classify as a list. Only an
    // UNWIND-sourced pin trips it — the gate's input is an UNWIND/FOR
    // source, which a pass-through item hands on (a projected alias
    // reads the same), while a projected parameter keeping its hits is
    // the documented property.
    if pinned.iter().any(|pin| {
        pin.source == PinSource::UnwindSource
            && !pin.binding.is_list_like()
            && pins.varlen_reused.contains(&pin.name)
    }) {
        return true;
    }
    plan_any_expr(plan, &mut |expr| {
        if let Some(base) = crate::expr_check::map_read_operand(expr) {
            return matches!(base, Expr::Variable(v) if any_non_map_pin(pinned, v));
        }
        if let Expr::Function { name, args, .. } = expr {
            if let Some(Expr::Variable(v)) = args.first() {
                return ValuePin::pins_named(pinned, v)
                    .any(|pin| crate::expr_check::call_rejects_first_arg(name, args, pin.binding));
            }
        }
        false
    })
}

/// Whether `plan` holds a typed-builtin call site whose verdict turns on
/// the parameter values in a way the template text does not capture
/// (REL8-2835): a call argument relate-core's static input table judges
/// — the argument itself a parameter, or a variable whose kind the
/// values decide (an UNWIND/FOR alias's uniform elements, a WITH/LET
/// item projected from a parameter, a placeholder or a pinned alias).
/// Reads the one pinned-scope walk's `StaticArgKind` payload
/// ([`collect_value_pins`]); a caller parameter never resolves as an
/// auto literal, so it reads the effective map directly.
fn plan_has_bound_typed_argument(
    plan: &LogicalPlan,
    pins: &Pins,
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
) -> bool {
    if pins.pins.is_empty() && params.is_empty() {
        return false;
    }
    plan_any_expr(plan, &mut |expr| {
        let Expr::Function { name, args, .. } = expr else {
            return false;
        };
        let Some(signature) =
            name.with_str(|name| relate_core::static_input_signature(&name.to_ascii_lowercase()))
        else {
            return false;
        };
        if !signature.judges_count(args.len()) {
            return false;
        }
        let rejected = args.iter().enumerate().any(|(position, arg)| {
            bound_arg_rejects(arg, &pins.pins, params, budget, signature, position)
        });
        rejected
    })
}

/// Whether the values decide a kind the table refuses for one call
/// argument: [`pinned_arg_kinds`] collects the candidates once — the
/// pins' kinds for a variable, the value-decision ladder's kind for a
/// placeholder, a caller's parameter or a literal, the decorated
/// element kinds for a parameter-itemed list, and the operator fold's
/// kinds for an operator expression over any of them — and one
/// rejection test runs over them (the one spelling). Every read is the
/// over-veto-safe direction: a collision costs one uncached compile, a
/// mask would serve a plan the cold compile rejects.
fn bound_arg_rejects(
    arg: &Expr,
    pins: &[ValuePin],
    params: &BTreeMap<String, Value>,
    budget: &mut CompFoldBudget,
    signature: &relate_core::StaticInputSignature,
    position: usize,
) -> bool {
    pinned_arg_kinds(arg, pins, params, budget)
        .into_iter()
        .any(|kind| relate_core::static_input_rejection(signature, position, &kind).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_of;

    #[test]
    fn plan_may_need_hit_veto_rejects_plans_without_candidate_sites() {
        for cypher in [
            "RETURN 1",
            "RETURN $x",
            "MATCH (n:User {id: $id}) RETURN n.id",
            "MATCH (n:User {id: 42}) RETURN n.id",
            "MATCH (n:User)-[r:KNOWS]->(m:User) RETURN n.id, m.id",
            "RETURN 1 + 2 * 3",
        ] {
            let plan = plan_of(cypher);
            assert!(
                HitVetoSites::scan(&plan).is_empty(),
                "expected plan_may_need_hit_veto to be false for `{cypher}`"
            );
        }
    }

    #[test]
    fn plan_may_need_hit_veto_admits_candidate_sites() {
        for (cypher, reason) in [
            ("RETURN [1, 2][0]", "subscript"),
            ("RETURN [1, 2][0..1]", "slice"),
            ("RETURN abs($x)", "typed-builtin function"),
            ("RETURN substring('abc', 1, 2)", "function"),
            ("UNWIND [1, 2] AS x RETURN x", "unwind clause"),
            ("UNWIND $list AS x RETURN x.prop", "unwind clause"),
            ("WITH $x AS x RETURN x.prop", "with pin"),
            ("CALL { RETURN $x AS x } RETURN x.prop", "nested return pin"),
            (
                "RETURN $x AS x NEXT RETURN x.prop",
                "multi-stage return pin",
            ),
        ] {
            let plan = plan_of(cypher);
            assert!(
                !HitVetoSites::scan(&plan).is_empty(),
                "expected plan_may_need_hit_veto to be true for `{cypher}` ({reason})"
            );
        }
    }
}
