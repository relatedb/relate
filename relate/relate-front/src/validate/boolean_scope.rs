//! The scope-ordered boolean-position pass: the boolean positions whose
//! operand a *binding* decides — a variable projected from a
//! statically-known expression (`WITH 1 AS x WHERE x`, live 2026.10.2 a
//! compile-time `Type mismatch: expected Boolean but was Integer`),
//! an `UNWIND`/`FOR` element from a homogeneous list, a pattern-bound
//! entity (`MATCH (n) … WHERE n` names `Node`), a subquery export, and
//! every expression over any of them (`NOT x`, `x AND true`, `x + 1`).
//! The front battery's env-less pass
//! ([`super::static_types::validate_static_operator_types`]) already
//! answered every operand its own text decides; this pass adds the
//! verdicts only the clause-ordered scope can reach, and its rejections
//! carry the same sentences the battery's do (one policy,
//! [`super::boolean_position`], two walks).
//!
//! The same walk also carries the arithmetic operand rule at every
//! expression node, boolean position or not (ADR-0788,
//! [`super::static_arithmetic::reject_arithmetic_node`]): the reference
//! types `-`, `*`, `/`, `%` and `^` operands wherever they are written,
//! and the binding environment this walk holds is what decides
//! `WITH 'a' AS s RETURN s * 2`, so the rule rides it rather than a
//! second scope-ordered walk.
//!
//! The scope model is not this module's: [`BooleanScopeVisit`] supplies
//! the derived-type payload ([`super::static_result::DerivedType`]) to
//! the one scope-ordered clause walk ([`super::scope::ordered`]), the
//! pattern positions' kinds come from the canonical pattern walk's
//! argument-kind fold, and the payload derivations resolve through the
//! derived-type model's own environment. Deliberate
//! under-approximation,
//! answered per row instead of at compile time (live types both): a
//! caller's *bound parameter* operand (`WHERE $p` with `p = 1` answers
//! `Type mismatch for parameter 'p': …` on the reference server) — the
//! pass reads only the statement text and its plan-cache placeholders,
//! which one cached plan fixes, so no plan-cache hit can flip a verdict
//! it made; and every quantifier/comprehension bound element (the
//! binder-shadow gap the sibling passes record too). A projection
//! item's aggregating boolean and arithmetic operands are the pass's one
//! typed aggregate position (live 2026.10.2, probed 2026-12-05;
//! ADR-0789): everywhere else an aggregate keeps the
//! aggregation-placement rules' own answer.
//!
//! A literal *spelling* keeps the planner's own pinned root rejection,
//! exactly as the battery's predicate roots do (`WHERE 1` answers the
//! planner's sentence, `WHERE x` over a typed binding answers this
//! pass's).

use relate_core::{PreviewFeatures, StaticArgKind};
use relate_error::EngineError;
use relate_names::SmallName;
use relate_parser::{Clause, Expr, LoadCSVClause, ReturnItem, Statement};

use crate::ast::boolean_slot::{for_each_boolean_slot, BooleanSlot};
use crate::ast::collect::binder_names;
use crate::ast::naming::effective_expr;
use crate::ast::tree::walk_expr;
use crate::ident_hash::{IdentHashMap, IdentHashSet};

use super::aggregation::AggregateOperands;
use super::boolean_position::{reject_operand_at, reject_predicate_at};
use super::scope::pattern_usage::bind_clause_arg_kinds;
use super::scope::{shadowed_scope_kind, walk_scope_ordered, ScopeOrderedVisit};
use super::static_arithmetic::reject_arithmetic_node;
use super::static_result::{derived_type_in, element_type, DerivedType};

/// The scope-ordered boolean-position pass's payload visitor: the
/// derived type each binding shape carries, and the boolean-position
/// checks every expression and predicate slot runs against the scope
/// the walk holds there.
struct BooleanScopeVisit {
    preview: PreviewFeatures,
}

/// The clause-scope environment of one check: the bindings the walk
/// holds, with the expression-local binder names shadowed through the
/// one shared scope lookup ([`shadowed_scope_kind`]) — a reference to
/// one reads the bound element (the recorded gap), never the
/// clause-scope twin it shadows.
struct ShadowedEnv<'a> {
    bindings: &'a IdentHashMap<SmallName, DerivedType>,
    shadowed: &'a IdentHashSet<SmallName>,
}

impl ShadowedEnv<'_> {
    fn resolve(&self, name: &SmallName) -> Option<DerivedType> {
        shadowed_scope_kind(self.bindings, self.shadowed, name).cloned()
    }
}

impl ScopeOrderedVisit<DerivedType> for BooleanScopeVisit {
    fn item_payload(
        &self,
        item: &ReturnItem,
        incoming: &IdentHashMap<SmallName, DerivedType>,
    ) -> Option<DerivedType> {
        derived_type_in(effective_expr(item), &|name| incoming.get(name).cloned())
    }

    fn unwind_payload(
        &self,
        source: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Option<DerivedType> {
        // An UNWIND/FOR source's element type: a list whose elements are
        // uniformly one decided kind binds the alias to that kind (live:
        // `UNWIND [1, 2] AS x` makes `x` an Integer) — the one
        // uniform-element fold, the same resolution `head()`'s return
        // reads.
        element_type(source, &|name| bindings.get(name).cloned())
            .map(|kind| DerivedType::Kind(*kind))
    }

    fn load_csv_payload(&self, load: &LoadCSVClause) -> Option<DerivedType> {
        // Every field of a LOAD CSV row is a String: `WITH HEADERS` makes
        // the row a map of them, the headerless form a list of them.
        Some(if load.with_headers {
            DerivedType::CsvRow
        } else {
            DerivedType::Kind(StaticArgKind::List(Some(Box::new(StaticArgKind::String))))
        })
    }

    fn pattern_payloads(
        &self,
        clause: &Clause,
    ) -> Result<Vec<(SmallName, DerivedType)>, EngineError> {
        // The canonical pattern walk's argument-kind fold — the same one
        // walk the sibling scoped passes read — projected onto this
        // pass's payload type. The fold's one error is the
        // nested-quantified-path structural rejection a hand-built AST
        // can carry; it propagates as the typed error the scope pass
        // raises for the same shape, never a panic.
        let mut kinds = IdentHashMap::default();
        bind_clause_arg_kinds(clause, &mut kinds)?;
        Ok(kinds
            .into_iter()
            .map(|(name, kind)| (name, DerivedType::Kind(kind)))
            .collect())
    }

    fn check_expr(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Result<(), EngineError> {
        // A non-projection expression's aggregate keeps the
        // aggregation-placement rules' own answer (live 2026.10.2:
        // `SET n.x = count(*) OR true` is the aggregation error), so
        // every expression this arm sees defers.
        self.positions_in(expr, bindings, AggregateOperands::PlacementsOwn)
    }

    /// A projection item is the one position whose aggregates the
    /// reference engine types (live 2026.10.2, probed 2026-12-05:
    /// `RETURN count(*) OR true` is the compile-time mismatch naming the
    /// kind's return), so its boolean operands carry the typed verdicts.
    fn check_projection_item(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Result<(), EngineError> {
        self.positions_in(expr, bindings, AggregateOperands::Typed)
    }

    fn check_predicate(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
    ) -> Result<(), EngineError> {
        // The WITH's tail `WHERE` is the one predicate slot the
        // clause-root enumeration does not also hand to `check_expr`;
        // a predicate's aggregate keeps the aggregation-placement rules'
        // own answer (live 2026.10.2: `WHERE count(*) OR true` is the
        // aggregation error), so the whole root defers.
        let shadowed = binder_names(expr)?;
        let env = ShadowedEnv {
            bindings,
            shadowed: &shadowed,
        };
        let resolve = |name: &SmallName| env.resolve(name);
        reject_predicate_at(
            AggregateOperands::PlacementsOwn,
            expr,
            self.preview,
            &resolve,
        )?;
        // The environment this root just built is the one its nested
        // positions walk under — the same reuse `positions_in` would
        // rebuild.
        check_positions(expr, &env, self.preview, AggregateOperands::PlacementsOwn)
    }
}

impl BooleanScopeVisit {
    /// One expression's boolean positions under one aggregate policy:
    /// the binder-shadow environment built once, then the slot walk —
    /// the three trait methods' shared body, each stating only its own
    /// position.
    fn positions_in(
        &self,
        expr: &Expr,
        bindings: &IdentHashMap<SmallName, DerivedType>,
        position: AggregateOperands,
    ) -> Result<(), EngineError> {
        let shadowed = binder_names(expr)?;
        let env = ShadowedEnv {
            bindings,
            shadowed: &shadowed,
        };
        check_positions(expr, &env, self.preview, position)
    }
}

/// Every expression node of one root: the one boolean-slot enumeration
/// ([`for_each_boolean_slot`]) answers each node's structural boolean
/// positions — the boolean operators' operands, every `CASE WHEN`
/// condition, a quantifier's or comprehension's inner `WHERE`, the
/// `allReduce()` predicate — against the already-built shadowed
/// environment; `position` is the calling position's own aggregate
/// policy ([`AggregateOperands`]). Each node then answers the
/// arithmetic operand rule ([`reject_arithmetic_node`]), whatever
/// position it sits in, under the same aggregate policy.
fn check_positions(
    expr: &Expr,
    env: &ShadowedEnv<'_>,
    preview: PreviewFeatures,
    position: AggregateOperands,
) -> Result<(), EngineError> {
    walk_expr(expr, &mut |expr| {
        let resolve = |name: &SmallName| env.resolve(name);
        for_each_boolean_slot(expr, &mut |operand, slot| match slot {
            BooleanSlot::Operand => reject_operand_at(position, operand, preview, &resolve),
            BooleanSlot::Predicate => reject_predicate_at(position, operand, preview, &resolve),
        })?;
        reject_arithmetic_node(expr, &resolve, position)
    })
}

/// The scope-ordered pass: the boolean positions over the bindings the
/// one scope-ordered clause walk holds at each clause. Scope-sensitive,
/// so it runs per top-level statement body — the sibling scoped passes'
/// entry shape — and its own walk covers the nested bodies.
pub(super) fn validate_scoped_boolean_positions(
    stmt: &Statement,
    preview: PreviewFeatures,
) -> Result<(), EngineError> {
    let visit = BooleanScopeVisit { preview };
    let mut bindings = IdentHashMap::default();
    walk_scope_ordered(stmt, &mut bindings, &visit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(query: &str) -> Result<(), EngineError> {
        let stmt = relate_parser::parse(query).expect("parse");
        validate_scoped_boolean_positions(&stmt, PreviewFeatures::none())
    }

    fn rejection(query: &str) -> EngineError {
        check(query).expect_err(&format!("`{query}` must be rejected at compile time"))
    }

    fn sentence(query: &str) -> String {
        rejection(query).to_string()
    }

    /// The binding-decided shapes the live probes verified (2026.10.2):
    /// a projection's, an UNWIND element's, a pattern binding's, a
    /// subquery export's, each with the reference's own sentence.
    #[test]
    fn binding_decided_boolean_positions_reject_with_live_sentences() {
        for (query, expected) in [
            (
                "WITH 1 AS x WHERE x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x WITH x AS y WHERE y RETURN y",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH date('2024-01-01') AS d WHERE d RETURN d",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Date",
            ),
            (
                "MATCH (n) WITH n AS x WHERE x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Node",
            ),
            (
                "MATCH (n) WHERE n RETURN n",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Node",
            ),
            // A binding outside the arithmetic lattice surfaces the
            // operand error (probed 2026.10.2: `n - 2` names `Node`).
            (
                "MATCH (n) WHERE n - 2 RETURN n",
                "InvalidArgumentType: Type mismatch: expected Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime but was Node",
            ),
            (
                "UNWIND [1] AS x WITH x AS y WHERE y RETURN y",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "CALL { RETURN 1 AS x } WITH x AS y WHERE y RETURN y",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            // The operators and predicate slots over a binding, and the
            // arithmetic a binding feeds.
            (
                "WITH 1 AS x WHERE NOT x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x WHERE x AND true RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x RETURN CASE WHEN x THEN 'a' ELSE 'b' END AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x RETURN ALL(y IN [1] WHERE x) AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x RETURN [y IN [1] WHERE x | y] AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x MATCH (n WHERE x) RETURN n",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH 1 AS x WHERE x + 1 RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "WITH n.x - n.y AS d WHERE d RETURN d",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime",
            ),
            // A list binding answers the list rule's binding arm — the
            // coercion sentence, however the list arrived (probed
            // 2026.10.2: a projected list literal and a var-length
            // relationship variable alike).
            (
                "WITH [1] AS xs WHERE xs RETURN xs",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "MATCH ()-[r*1..2]->() WITH r AS x WHERE x RETURN x",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "WITH [1] AS xs RETURN xs AND true AS c",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "WITH [1] AS xs RETURN all(x IN [1, 2] WHERE xs) AS c",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
        ] {
            assert_eq!(sentence(query), expected, "`{query}`");
        }
    }

    /// A projection item's aggregating boolean operands are typed during
    /// semantic analysis (live 2026.10.2, probed 2026-12-05): the
    /// aggregate kind's return names the mismatch — `count` an Integer,
    /// `sum`/`avg` the temporal-numbers union, `collect` the list
    /// rule's coercion sentence, `percentileDisc` the numeric union —
    /// in a `RETURN` and a `WITH` item alike, and the projected type
    /// carries into the WITH's tail `WHERE` through its binding.
    #[test]
    fn projection_item_aggregating_boolean_operands_reject_with_live_sentences() {
        for (query, expected) in [
            (
                "MATCH (n) RETURN count(*) OR true AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "MATCH (n) RETURN count(n) AND false AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "MATCH (n) RETURN count(DISTINCT n) XOR true AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "MATCH (n) RETURN sum(n.age) OR true AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Float, Integer or Duration",
            ),
            (
                "MATCH (n) RETURN collect(n) OR true AS c",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
            (
                "MATCH (n) RETURN percentileDisc(n.age, 1) OR true AS c",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Float or Integer",
            ),
            (
                "MATCH (n) WITH count(*) OR true AS x RETURN x",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Integer",
            ),
            (
                "MATCH (n) WITH sum(n.age) AS s WHERE s OR true RETURN s",
                "InvalidArgumentType: Type mismatch: expected Boolean but was Float, Integer or Duration",
            ),
            (
                "MATCH (n) WITH collect(n) AS xs WHERE xs RETURN xs",
                "SyntaxError: Coercion of list to boolean is not allowed. Please use `NOT isEmpty(...)` instead.",
            ),
        ] {
            assert_eq!(sentence(query), expected, "`{query}`");
        }
    }

    /// The stays-green side: `min`/`max` stay per-row (the reference
    /// answers them per row too), a bare aggregate projection is no
    /// boolean position, a comparison or null test around one is
    /// boolean, and the positions the aggregation-placement rules own
    /// keep their own answers — this pass defers (a `WHERE` aggregate,
    /// bare or nested in the predicate's comparisons), so the planner's
    /// aggregation rejection is never masked.
    #[test]
    fn aggregate_positions_the_reference_leaves_alone_keep_their_answers() {
        for query in [
            "MATCH (n) RETURN min(n.age) OR true AS c",
            "MATCH (n) RETURN max(n.age) AND false AS c",
            "MATCH (n) RETURN count(*) AS c",
            "MATCH (n) RETURN (count(*) > 1) OR true AS c",
            "MATCH (n) RETURN count(*) IS NULL OR true AS c",
            "MATCH (n:Person) WHERE count(*) OR true RETURN n",
            "MATCH (n:Person) WHERE n.age > 1 OR count(*) > 1 RETURN n",
        ] {
            check(query).unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }

    /// The controls: an undecided binding keeps the runtime's answer, a
    /// boolean binding is admitted, a literal spelling keeps the
    /// planner's own rejection, and an expression-local binder's
    /// variable never borrows its clause-scope twin's type.
    #[test]
    fn undecided_and_admitted_bindings_keep_their_answers() {
        for query in [
            "WITH n.x AS v WHERE v RETURN v",
            "MATCH (n) WHERE n.name RETURN n",
            "UNWIND [1, 'a'] AS x WITH x AS y WHERE y RETURN y",
            "UNWIND $l AS x WITH x AS y WHERE y RETURN y",
            "WITH true AS b WHERE b RETURN b",
            "WITH null AS z WHERE z RETURN z",
            "WITH 1 AS x WHERE $p RETURN x",
            "WITH 1 AS x MATCH (n) WHERE n.x RETURN n",
            // The quantifier's own variable shadows the clause-scope
            // twin inside its body.
            "WITH 1 AS p RETURN any(p IN ['a'] WHERE p) AS c",
            // A map comprehension's binders shadow the same way — the
            // one binder-table derivation (the map comprehension's
            // value binder was missing from the hand-spelled shadow set
            // this change first carried).
            "WITH 1 AS p RETURN {k : p IN {x: 1} WHERE p | k : p} AS c",
            // A literal spelling is the planner's, never this pass's.
            "WITH 1 AS x WHERE 1 RETURN x",
            "MATCH (n WHERE 1) RETURN n",
            "RETURN CASE WHEN 1 THEN 'a' ELSE 'b' END AS c",
        ] {
            check(query).unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }

    /// Arithmetic operands are typed at every node, not only in a
    /// boolean position (ADR-0788, live 2026.10.1): a binding-decided,
    /// literal or typed-builtin operand no pair admits is the
    /// reference's own sentence, in a projection, a `SET` value, a
    /// comprehension or a `CASE` branch alike.
    #[test]
    fn arithmetic_operands_are_typed_wherever_written() {
        let three = "Float, Integer or Duration";
        let eight = "Float, Integer, Duration, Date, Time, LocalTime, LocalDateTime or DateTime";
        for (query, expected, was) in [
            (
                "WITH 'a' AS s RETURN s * 9223372036854775807 * 2 AS r",
                three,
                "String",
            ),
            ("WITH 'a' AS s RETURN 2 * s AS r", three, "String"),
            ("WITH 'a' AS s RETURN s - 2 AS r", eight, "String"),
            (
                "WITH 'a' AS s RETURN s % 2 AS r",
                "Float or Integer",
                "String",
            ),
            ("WITH 'a' AS s RETURN s ^ 2 AS r", "Float", "String"),
            ("WITH true AS s RETURN s / 2 AS r", three, "Boolean"),
            ("WITH [1] AS s RETURN s * 2 AS r", three, "List<Integer>"),
            ("UNWIND ['a'] AS x RETURN x * 2 AS r", three, "String"),
            ("MATCH (n) RETURN n * 2 AS r", three, "Node"),
            ("RETURN toString(1) * 2 AS r", three, "String"),
            (
                "RETURN duration('P1D') * duration('P1D') AS r",
                "Float or Integer",
                "Duration",
            ),
            ("RETURN 2 - date() AS r", "Float or Integer", "Date"),
            ("RETURN null * 'a' AS r", three, "String"),
            ("MATCH (n) SET n.x = 'a' * 2", three, "String"),
            ("RETURN [x IN [1] | 'a' * 2] AS r", three, "String"),
            (
                "RETURN CASE WHEN true THEN 'a' * 2 END AS r",
                three,
                "String",
            ),
            (
                "CALL { WITH 'a' AS s RETURN s * 2 AS r } RETURN r",
                three,
                "String",
            ),
        ] {
            assert_eq!(
                sentence(query),
                format!("InvalidArgumentType: Type mismatch: expected {expected} but was {was}"),
                "`{query}`"
            );
        }
    }

    /// A subscript over a uniformly typed list reads its element (a
    /// slice the list), whatever the index, and a projection item types
    /// its aggregates' returns — `collect` decorated with its argument's
    /// kind (ADR-0789, live 2026.10.1).
    #[test]
    fn list_elements_and_projection_aggregates_are_typed_operands() {
        let three = "Float, Integer or Duration";
        for (query, expected, was) in [
            ("WITH ['a'] AS l RETURN l[0] * 2 AS r", three, "String"),
            ("RETURN ['a'][0] * 2 AS r", three, "String"),
            ("RETURN ['a'][5] * 2 AS r", three, "String"),
            ("RETURN ['a'][-1] * 2 AS r", three, "String"),
            (
                "WITH ['a'] AS l, 0 AS i RETURN l[i] * 2 AS r",
                three,
                "String",
            ),
            ("RETURN 2 * [[1]][0] AS r", three, "List<Integer>"),
            (
                "RETURN [['a']][0][0] % 2 AS r",
                "Float or Integer",
                "String",
            ),
            ("RETURN ['a'][0..1] * 2 AS r", three, "List<String>"),
            ("RETURN [date()][0] / 2 AS r", three, "Date"),
            ("RETURN [1][0] ^ 'a' AS r", "Float", "String"),
            ("RETURN collect(1) * 2 AS r", three, "List<Integer>"),
            (
                "RETURN collect(DISTINCT 'a') / 2 AS r",
                three,
                "List<String>",
            ),
            ("RETURN 2 * collect(1) AS r", three, "List<Integer>"),
            ("RETURN collect(null) * 2 AS r", three, "List<T>"),
            ("MATCH (n) RETURN collect(n) * 2 AS r", three, "List<Node>"),
            ("MATCH (n) RETURN collect(n.x) * 2 AS r", three, "List<T>"),
            ("RETURN count(*) * 'a' AS r", three, "String"),
            ("RETURN max(1) * 'a' AS r", three, "String"),
            ("RETURN collect('a')[0] * 2 AS r", three, "String"),
            ("WITH collect(1) * 2 AS x RETURN x", three, "List<Integer>"),
            (
                "RETURN CASE WHEN true THEN collect(1) * 2 END AS r",
                three,
                "List<Integer>",
            ),
        ] {
            assert_eq!(
                sentence(query),
                format!("InvalidArgumentType: Type mismatch: expected {expected} but was {was}"),
                "`{query}`"
            );
        }
    }

    /// A subscript reading a list is a list in a boolean position, one
    /// reading a scalar the scalar (ADR-0789, live 2026.10.1).
    #[test]
    fn a_typed_list_read_in_a_boolean_position_names_its_type() {
        for query in [
            "RETURN [[1]][0] OR true AS r",
            "RETURN [1][0..1] OR true AS r",
            "WITH [[1]] AS l RETURN l[0] OR true AS r",
            "RETURN head([[1]]) OR true AS r",
        ] {
            assert!(
                sentence(query).contains("Coercion of list to boolean"),
                "`{query}`"
            );
        }
        for (query, was) in [
            ("WITH [1] AS l WHERE l[0] RETURN 1 AS r", "Integer"),
            ("RETURN ['a'][0] AND true AS r", "String"),
            ("RETURN collect(1)[0] OR true AS r", "Integer"),
        ] {
            assert_eq!(
                sentence(query),
                format!("InvalidArgumentType: Type mismatch: expected Boolean but was {was}"),
                "`{query}`"
            );
        }
    }

    /// The arithmetic stays-green side: `+` (also concatenation and
    /// append), an undecided operand (a property, a parameter, a
    /// heterogeneous or map element, a mixed `UNWIND`), a numeric
    /// aggregate, a malformed aggregate (its arity rejection is first)
    /// and an aggregate outside a projection keep the runtime's answer.
    #[test]
    fn undecided_arithmetic_operands_keep_their_answers() {
        for query in [
            "WITH 'a' AS s RETURN s + 2 AS r",
            "WITH {a: 1} AS m RETURN m.a * 2 AS r",
            "RETURN $p * 2 AS r",
            "RETURN $p[0] * 2 AS r",
            "RETURN ['a', 1][0] * 2 AS r",
            "RETURN ['a', null][0] * 2 AS r",
            "RETURN [null][0] * 2 AS r",
            "RETURN {k: 'a'}['k'] * 2 AS r",
            "RETURN [x IN ['a'] | x][0] * 2 AS r",
            "RETURN ['a'][0] + 2 AS r",
            "RETURN collect(1) + 2 AS r",
            "RETURN [duration('P1D')][0] * 2 AS r",
            "UNWIND ['a', 1] AS s RETURN s * 9223372036854775807 * 2 AS r",
            "MATCH (n) RETURN count(n) * 2 AS r",
            "RETURN sum(1) * 2 AS r",
            "RETURN min('a') * 2 AS r",
            "RETURN percentileDisc(1) * 'a' AS r",
            "MATCH (n) SET n.x = collect(1) * 2",
            "WITH 2 AS x RETURN x * 2.5 - 1 AS r",
            "RETURN duration('P1D') * 2 AS r",
        ] {
            check(query).unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }
    /// A LOAD CSV row's fields are Strings (live 2026.10.1: `1 / row.field1`
    /// is the compile-time `Type mismatch: expected Float or Integer but
    /// was String`): a `WITH HEADERS` row's static field read and a
    /// headerless row's element read both type as String, so arithmetic
    /// over them is rejected before any row is read.
    #[test]
    fn load_csv_row_fields_type_as_strings_in_arithmetic() {
        assert!(sentence(
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN 1 / row.field1 AS r"
        )
        .contains("Type mismatch: expected Float or Integer but was String"));
        for query in [
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN 1 / row.field1 AS r",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN row.a * 2 AS r",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row WITH row RETURN 2 - (row.a) AS r",
            "LOAD CSV FROM 'file:///a.csv' AS row RETURN 1 / row[0] AS r",
        ] {
            let got = sentence(query);
            assert!(
                got.contains("Type mismatch: expected") && got.contains("but was String"),
                "`{query}`: {got}"
            );
        }
    }

    /// What a LOAD CSV row does not decide stays green: `+` (string
    /// concatenation), the row itself, a dynamic key, a function that
    /// reads the field, a re-bound alias, and a field read once a `WITH`
    /// has re-bound the row name to something else.
    #[test]
    fn load_csv_row_reads_that_are_not_decided_stay_green() {
        for query in [
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN row.a + 1 AS r",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN toInteger(row.a) / 2 AS r",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN row['a'] / 2 AS r",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row WITH {a: 1} AS row RETURN row.a / 2 AS r",
            "LOAD CSV WITH HEADERS FROM 'file:///a.csv' AS row RETURN row / 2 AS r",
            "WITH {a: 'x'} AS row RETURN row.a / 2 AS r",
        ] {
            check(query).unwrap_or_else(|error| panic!("`{query}` must stay green: {error}"));
        }
    }
}
