//! The plan-cache hit veto's value-dependent classes (ADR-0651's ledger;
//! the facade's admission calls [`plan_has_bound_value_dependent_site`]
//! on every cache hit): the classes of statement validity that turn on
//! the parameter *values* in a way the template text does not capture, so
//! a hit under different values must fall to an uncached compile — which
//! re-derives the class under those parameters and reports the compile
//! error itself. Four classes, one classifier each, all run under the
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
//!   the read.
//!
//! The last three read ONE pinned-scope walk ([`collect_value_pins`]):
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

use relate_core::{StaticArgKind, Value};
use relate_ir::Expr;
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

/// Whether `plan`'s validity turns on the parameter values in a way the
/// template text does not capture — the one hit-veto verb the facade's
/// admission calls. The auto-literal guard installs once; each class
/// classifier runs under it. A hit answering `true` is vetoed into an
/// uncached compile, which re-derives the class under these parameters
/// and reports the compile error itself. A pass whose comprehension
/// budget spends itself vetoes the same way — the safe direction, one
/// uncached compile (`fold::CompFoldBudget`).
pub fn plan_has_bound_value_dependent_site(
    plan: &LogicalPlan,
    params: &BTreeMap<String, Value>,
) -> bool {
    let _auto = relate_core::AutoLiteralGuard::install(params);
    let mut budget = CompFoldBudget::new(COMP_FOLD_LIMIT);
    let pins = collect_value_pins(plan, params, &mut budget);
    plan_has_bound_float_integer_site(plan)
        || plan_has_bound_unwind_element_access(plan, &pins)
        || plan_has_bound_typed_argument(plan, &pins, params, &mut budget)
        || plan_has_bound_list_subscript(plan, &pins, params, &mut budget)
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
    pins.iter()
        .any(|pin| pin.name == *name && pin.binding.is_statically_non_map())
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
                return pinned
                    .iter()
                    .filter(|pin| pin.name == *v)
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
