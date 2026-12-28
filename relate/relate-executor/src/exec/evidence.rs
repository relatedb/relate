//! One clause's read-and-write evidence (ADR-0748, widened to property
//! evidence by ADR-1066 and entity-deletion evidence by ADR-1067): the
//! [`ClauseEvidence`] facts and the one [`clause_evidence`] walk that
//! folds them, read by the `IN TRANSACTIONS` parity admission and the
//! `CALL { … }` product's park admission. The eager clause boundary's
//! named reads and writes are the footprint's own walk
//! (`exec/footprint.rs`, ADR-0859).

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_ir::{
    walk_clauses_with, walk_pattern_payloads, Clause, ClauseVisitor, Expr, ExprRole,
    MapProjectionItem, PathPattern, PatternPayload, RemoveItem, SetItem,
};
use relate_names::SmallName;
use relate_planner::{clause_reads_graph, ClauseReadsGraph};

use super::mutates_store;

/// Which properties of a variable a location names (ADR-1066): one
/// named key, or [`PropKey::Any`] for the forms that touch an unnamed
/// key set — a dynamic access (`n[k]`), a non-literal map write
/// (`SET n = $map`), a whole-node read (`properties(n)`, `n {.*}`, the
/// node-copy `SET h = n`). `Any` on either side of
/// [`PropLocation::observes`] matches every key of the same variable.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PropKey {
    Named(SmallName),
    Any,
}

/// One tracked property location (ADR-1066): the variable a property
/// sits on, and which of its keys.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PropLocation {
    pub(crate) var: SmallName,
    pub(crate) key: PropKey,
}

impl PropLocation {
    /// One named key of `var`.
    fn named(var: &SmallName, key: &SmallName) -> Self {
        Self {
            var: var.clone(),
            key: PropKey::Named(key.clone()),
        }
    }

    /// Every property of `var` — the any-key form.
    fn any(var: &SmallName) -> Self {
        Self {
            var: var.clone(),
            key: PropKey::Any,
        }
    }

    /// Whether a read of `self` observes a write of `write` (ADR-1066):
    /// same variable, and the keys equal or either side the any-key
    /// form.
    pub(crate) fn observes(&self, write: &Self) -> bool {
        self.var == write.var
            && (self.key == PropKey::Any || write.key == PropKey::Any || self.key == write.key)
    }
}

impl ClauseEvidence {
    /// The variables this clause touches in a shape that must load
    /// their entity (ADR-1067): a property read of the variable (any
    /// key — the ADR-1066 walk's read half) or a hard write on it (the
    /// vocabulary [`EntityEvidence::hard_writes`] names). Derived from
    /// the walk's own facts, never collected twice.
    pub(crate) fn raising_touches(&self) -> impl Iterator<Item = &SmallName> + '_ {
        self.props
            .reads
            .iter()
            .map(|location| &location.var)
            .chain(self.entity.hard_writes.iter())
    }
}

/// The one access-shape recognizer both property halves read
/// (ADR-1066): the static `<var>.<key>` pair through the canonical
/// [`relate_ir::var_prop`], and the dynamic `<var>[<key>]` bracket as
/// the any-key form — a target's bracket lowers to
/// [`Expr::DynamicProperty`], a read-position bracket to
/// [`Expr::Subscript`], so both variants name the same location. Any
/// other shape names no location.
fn access_location(expr: &Expr) -> Option<PropLocation> {
    if let Some((var, key)) = relate_ir::var_prop(expr) {
        return Some(PropLocation::named(var, key));
    }
    let base = match expr {
        Expr::DynamicProperty { expr, .. } | Expr::Subscript { expr, .. } => expr.as_ref(),
        _ => return None,
    };
    let Expr::Variable(var) = base else {
        return None;
    };
    Some(PropLocation::any(var))
}

/// The property locations a clause's tree reads and the locations its
/// update items write (ADR-1066) — the evidence fold's published half,
/// carried by [`ClauseEvidence`] as its `props` field.
#[derive(Default)]
pub(crate) struct PropEvidence {
    /// The locations this clause's expressions read — everything nested
    /// inside it included, landing on its slot — a `SET`/`REMOVE`
    /// item's own target exempt (a write location, not an
    /// observation).
    pub(crate) reads: HashSet<PropLocation>,
    /// The locations this clause writes — item targets, whole-map
    /// targets, `CREATE`/`MERGE` payload keys — everything nested
    /// inside it included, landing on its slot.
    pub(crate) writes: HashSet<PropLocation>,
}

/// The entity evidence (ADR-1067): the variables a clause's `DELETE`
/// targets name, and the variables whose entity its write shapes must
/// load — two halves of the delete-crossing rule whose third half, the
/// raising-touch *read*, lives in the property walk's
/// [`PropEvidence::reads`] (any key of the variable) and is derived
/// there, never re-collected.
#[derive(Default)]
pub(crate) struct EntityEvidence {
    /// Every variable this clause's `DELETE`/`DETACH DELETE` target
    /// subtrees name — a computed target (`coalesce(a, r)`, a list)
    /// names everything it may resolve through, so overcounting only
    /// forgoes the pass (per row is the reference semantics the
    /// per-row path runs), never undercounting a divergence.
    pub(crate) deletes: HashSet<SmallName>,
    /// The variables this clause writes in a shape that must load
    /// their entity: a label `SET`/`REMOVE` item's target, a `CREATE`
    /// pattern's named node positions.
    pub(crate) hard_writes: HashSet<SmallName>,
}

/// One clause's read-and-write evidence — the facts the `IN
/// TRANSACTIONS` parity admission (ADR-0748, ADR-1066, ADR-1067) asks
/// about a clause: whether the clause itself reads the graph (the
/// planner's per-clause verdict, a `MATCH` or a `MERGE`'s pattern),
/// whether a procedure call inside it leaves its reads — and,
/// unregistered, its writes — unknown, whether a graph-reading
/// *expression* inside it reads, and whether it writes the store. The
/// read facts are kept apart because the admission asks which kind: a
/// clause-verdict read is coincident with a same-slot write where a
/// graph-reading expression never is. The property facts
/// ([`PropEvidence`], ADR-1066) carry the same question at property
/// granularity, per location; the entity facts ([`EntityEvidence`],
/// ADR-1067) carry it at variable grain for the delete-crossing rule.
#[derive(Default)]
#[expect(clippy::struct_excessive_bools, reason = "predates the lint")]
pub(crate) struct ClauseEvidence {
    /// A clause-verdict read (the planner's `Reads` arm).
    pub(crate) reads: bool,
    /// A procedure call whose reads the IR cannot name (the `Opaque`
    /// arm — an unregistered procedure's writes are not knowable
    /// either).
    pub(crate) opaque: bool,
    /// A graph-reading expression anywhere inside the clause.
    pub(crate) expr_reads: bool,
    /// A store write ([`mutates_store`], `LOAD CSV` excluded).
    pub(crate) writes: bool,
    /// The property evidence (ADR-1066).
    pub(crate) props: PropEvidence,
    /// The entity-deletion evidence (ADR-1067): the `DELETE` targets
    /// and the label/endpoint writes that must load their entity.
    pub(crate) entity: EntityEvidence,
}

/// The one entity-variable sweep both halves of the entity evidence
/// share (ADR-1067): every variable `expr`'s subtree names, through the
/// canonical read-set collector — a computed target (`coalesce(a, r)`,
/// a list, a comprehension) names everything it may resolve through,
/// comprehension-bound identifiers excluded — folded into `into`, so
/// the delete targets and the label targets answer one sweep policy.
/// Overcounting only forgoes the batch pass, per row being the
/// reference semantics.
fn sweep_entity_vars(expr: &Expr, into: &mut HashSet<SmallName>) {
    let mut names = HashSet::new();
    relate_ir::expr_vars(expr, &mut names);
    into.extend(names.iter().map(|name| SmallName::from_name(name.as_str())));
}

/// One clause's [`ClauseEvidence`], folded in a single
/// [`walk_clauses_with`](relate_ir::walk_clauses_with) pass — the
/// visitor seam, because the clause half and the expression half
/// borrow one state — over the clause and everything nested inside it
/// (`CALL { … }` bodies, `WHEN`/`ELSE` branches, `FOREACH` bodies,
/// expression subqueries): the planner's per-clause read verdict
/// ([`clause_reads_graph`](relate_planner::clause_reads_graph)), the
/// expression walk's [`Expr::reads_graph`](relate_ir::Expr::reads_graph),
/// and this layer's [`mutates_store`] — so no consumer of the facts
/// walks the vocabulary a second time. The pinned vocabulary, never a
/// second clause table: a new clause variant fails compilation in the
/// canonical match, not silently here. The property facts
/// (ADR-1066) fold in the same pass: reads from the expression walk
/// (a `SET`/`REMOVE` item's access-shaped target exempt by node
/// identity — the walk visits a clause before its expressions, so the
/// clause's targets are registered by the time they arrive), writes
/// from the clause's own items and pattern payloads.
pub(crate) fn clause_evidence(clause: &Clause) -> ClauseEvidence {
    let mut evidence = ClauseEvidence::default();
    let _ = walk_clauses_with(
        std::slice::from_ref(clause),
        &mut EvidenceFold {
            evidence: &mut evidence,
            write_targets: HashSet::new(),
        },
    );
    evidence
}

/// The evidence fold's one visitor state (ADR-0748, ADR-1066): the
/// accumulating evidence — the property facts written straight into
/// its `props` record — beside the `SET`/`REMOVE` property-item
/// targets of the clauses visited so far, by node identity: each is
/// visited as an expression exactly once, right after its clause, and
/// is a write location the read half exempts. Only access-shaped
/// targets (`<var>.<key>`, `<var>[<key>]`) need the exemption; a
/// whole-map item's bare-variable target records no read either way.
struct EvidenceFold<'e> {
    evidence: &'e mut ClauseEvidence,
    write_targets: HashSet<*const Expr>,
}

impl<'a> ClauseVisitor<'a> for EvidenceFold<'_> {
    fn on_clause(&mut self, clause: &'a Clause, _nested: bool) -> ControlFlow<()> {
        match clause_reads_graph(clause) {
            ClauseReadsGraph::Reads => self.evidence.reads = true,
            ClauseReadsGraph::Opaque => self.evidence.opaque = true,
            ClauseReadsGraph::DoesNotRead => {}
        }
        self.evidence.writes |= mutates_store(clause);
        self.note_clause(clause);
        ControlFlow::Continue(())
    }

    fn on_expr(&mut self, expr: &'a Expr, _role: ExprRole) -> ControlFlow<()> {
        self.evidence.expr_reads |= expr.reads_graph();
        if !self.write_targets.contains(&(expr as *const Expr)) {
            self.note_read(expr);
        }
        ControlFlow::Continue(())
    }
}

impl EvidenceFold<'_> {
    /// The clause evidence of one clause's own update items and pattern
    /// payloads — the property half (ADR-1066) and the entity half
    /// (ADR-1067) of its own shapes; everything nested inside it lands
    /// on its host's slot through the same walk, so only the host's
    /// own shapes are matched here.
    fn note_clause(&mut self, clause: &Clause) {
        match clause {
            Clause::Set { items, .. } => {
                for item in items {
                    self.note_set_item(item);
                }
            }
            Clause::Remove { items, .. } => {
                for item in items {
                    self.note_remove_item(item);
                }
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
                ..
            } => {
                self.note_pattern_writes(pattern);
                for item in on_create.iter().chain(on_match) {
                    self.note_set_item(item);
                }
            }
            Clause::Create { patterns, .. } => {
                for pattern in patterns {
                    // One payload walk for both halves (ADR-1066,
                    // ADR-1067): the property writes and the hard
                    // write every named node position carries — the
                    // pattern is enumerated once, never re-walked.
                    walk_pattern_payloads(pattern, &mut |payload| {
                        self.note_payload_write(payload);
                        if let PatternPayload::Node(node) = payload {
                            if let Some(var) = &node.variable {
                                self.evidence.entity.hard_writes.insert(var.clone());
                            }
                        }
                    });
                }
            }
            Clause::Delete { expressions, .. } => {
                self.note_delete_targets(expressions);
            }
            // The exhaustive no-evidence arm: none of these carries
            // update items or pattern payloads of its own — a nested
            // body's items arrive as their own clause visits — so a
            // new clause variant fails compilation here and its author
            // decides its property and entity evidence, never silently
            // reading as none.
            Clause::Catalog(_)
            | Clause::Match { .. }
            | Clause::Call { .. }
            | Clause::With { .. }
            | Clause::Unwind { .. }
            | Clause::Return { .. }
            | Clause::CreateIndex { .. }
            | Clause::DropIndex { .. }
            | Clause::ShowIndexes
            | Clause::Finish
            | Clause::LoadCsv { .. }
            | Clause::CallSubquery { .. }
            | Clause::Conditional { .. }
            | Clause::Foreach { .. }
            | Clause::Use { .. } => {}
        }
    }

    /// One `SET` item's property evidence: the target a write
    /// (registered for the read half's exemption), a whole-map item's
    /// bare-variable value a whole-node read (the node copy
    /// `SET h = n`).
    fn note_set_item(&mut self, item: &SetItem) {
        match item {
            SetItem::Property { target, .. } => {
                self.write_targets.insert(target);
                self.note_target_write(target);
            }
            SetItem::ReplaceAll { target, value } | SetItem::MergeMap { target, value } => {
                if let Expr::Variable(var) = target {
                    self.evidence.props.writes.insert(PropLocation::any(var));
                }
                if let Expr::Variable(var) = value {
                    self.evidence.props.reads.insert(PropLocation::any(var));
                }
            }
            SetItem::Labels { target, .. } | SetItem::LabelsFunction { target, .. } => {
                self.note_label_target(target);
            }
        }
    }

    /// One `REMOVE` item's property evidence: a property target a
    /// write (registered for the read half's exemption); a label
    /// removal writes no property.
    fn note_remove_item(&mut self, item: &RemoveItem) {
        match item {
            RemoveItem::Property { target } => {
                self.write_targets.insert(target);
                self.note_target_write(target);
            }
            RemoveItem::Labels { target, .. } => {
                self.note_label_target(target);
            }
        }
    }

    /// One label item's target — the entity evidence's write half
    /// (ADR-1067): a label `SET`/`REMOVE` must load its target's
    /// entity, so every variable the target subtree names (the delete
    /// half's own sweep policy, [`sweep_entity_vars`]) is a hard write.
    fn note_label_target(&mut self, target: &Expr) {
        sweep_entity_vars(target, &mut self.evidence.entity.hard_writes);
    }

    /// The entity evidence of one `DELETE` clause's targets
    /// (ADR-1067): every variable each target subtree names, through
    /// the canonical read-set collector — a computed target
    /// (`coalesce(a, r)`, a list, a comprehension) names everything it
    /// may resolve through, comprehension-bound identifiers excluded.
    fn note_delete_targets(&mut self, expressions: &[Expr]) {
        for target in expressions {
            sweep_entity_vars(target, &mut self.evidence.entity.deletes);
        }
    }

    /// One `SET`/`REMOVE` property-item target's write, through the
    /// shared [`access_location`] recognizer.
    fn note_target_write(&mut self, target: &Expr) {
        if let Some(location) = access_location(target) {
            self.evidence.props.writes.insert(location);
        }
    }

    /// The property locations a `CREATE`/`MERGE` pattern's payloads
    /// write — the [`Self::note_payload_write`] half over the
    /// canonical payload walk; the `CREATE` arm runs its own walk to
    /// fold the entity half in beside it.
    fn note_pattern_writes(&mut self, pattern: &PathPattern) {
        walk_pattern_payloads(pattern, &mut |payload| self.note_payload_write(payload));
    }

    /// One payload's property write (ADR-1066): its literal map keys on
    /// its anchor variable — a map that does not spell its keys
    /// literally (a parameter) writes every property of the anchor.
    fn note_payload_write(&mut self, payload: PatternPayload) {
        let properties = match payload {
            PatternPayload::Node(node) => node.properties.as_ref(),
            PatternPayload::Relationship(rel) => rel.properties.as_ref(),
            // A quantified group's subpath name binds no property map.
            PatternPayload::Quantified(_) => return,
        };
        let Some(var) = payload.variable() else {
            return;
        };
        match properties {
            Some(Expr::Map(entries)) => {
                for (key, _) in entries {
                    self.evidence
                        .props
                        .writes
                        .insert(PropLocation::named(var, &SmallName::from_name(key)));
                }
            }
            Some(_) => {
                self.evidence.props.writes.insert(PropLocation::any(var));
            }
            None => {}
        }
    }

    /// The property locations one expression *node* reads (ADR-1066):
    /// the shapes a bound variable's properties flow through — the
    /// shared [`access_location`] access shapes, the registry's
    /// entity-state readers (`properties(n)`, `keys(n)` and kin — the
    /// first variable argument names a whole-node location; a
    /// render-only call like `toString(n)` carries no registry flag
    /// and stays outside), and a map projection's `.key`/`.*` items on
    /// a variable base. Child expressions (an access's base, a map
    /// projection's explicit values) arrive as their own nodes; a bare
    /// variable elsewhere is an identity read (or a runtime type
    /// error).
    fn note_read(&mut self, expr: &Expr) {
        self.note_access_read(expr);
        match expr {
            Expr::Function { name, args, .. } if name.with_str(crate::eval::reads_entity_state) => {
                if let Some(Expr::Variable(var)) = args.first() {
                    self.evidence.props.reads.insert(PropLocation::any(var));
                }
            }
            Expr::MapProjection { expr: base, items } => {
                let Expr::Variable(var) = base.as_ref() else {
                    return;
                };
                for item in items {
                    match item {
                        MapProjectionItem::Property { key } => {
                            self.evidence
                                .props
                                .reads
                                .insert(PropLocation::named(var, key));
                        }
                        MapProjectionItem::AllProperties => {
                            self.evidence.props.reads.insert(PropLocation::any(var));
                        }
                        MapProjectionItem::KeyValue { .. } | MapProjectionItem::Variable { .. } => {
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// An access-shaped expression's location, read — the read half's
    /// mirror of [`Self::note_target_write`].
    fn note_access_read(&mut self, expr: &Expr) {
        if let Some(location) = access_location(expr) {
            self.evidence.props.reads.insert(location);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(name: &str) -> Expr {
        Expr::Variable(SmallName::from_name(name))
    }

    fn prop(name: &str, key: &str) -> Expr {
        Expr::property(var(name), SmallName::from_name(key))
    }

    fn set_clause(items: Vec<SetItem>) -> Clause {
        Clause::Set {
            items,
            span: Default::default(),
        }
    }

    fn assign(target: Expr, value: Expr) -> SetItem {
        SetItem::Property { target, value }
    }

    fn loc(name: &str, key: PropKey) -> PropLocation {
        PropLocation {
            var: SmallName::from_name(name),
            key,
        }
    }

    fn named(key: &str) -> PropKey {
        PropKey::Named(SmallName::from_name(key))
    }

    fn any() -> PropKey {
        PropKey::Any
    }

    fn locs(items: &[PropLocation]) -> HashSet<PropLocation> {
        items.iter().cloned().collect()
    }

    /// The measured divergence's own shape (ADR-1066): a later `SET`
    /// reading the property an earlier `SET` writes, while each
    /// clause's own RHS stays same-slot coincident.
    #[test]
    fn two_sets_track_the_read_and_the_write_per_clause() {
        let first = clause_evidence(&set_clause(vec![assign(prop("g", "v"), prop("g", "v"))]));
        let second = clause_evidence(&set_clause(vec![assign(prop("g", "w"), prop("g", "v"))]));
        assert_eq!(first.props.reads, locs(&[loc("g", named("v"))]));
        assert_eq!(first.props.writes, locs(&[loc("g", named("v"))]));
        assert_eq!(second.props.reads, locs(&[loc("g", named("v"))]));
        assert_eq!(
            second.props.writes,
            locs(&[loc("g", named("w"))]),
            "the second clause's own target is a write, not a read"
        );
    }

    /// A `SET`/`REMOVE` item's target is a write location, never an
    /// observation: the read half exempts it by node identity, so a
    /// value-free write clause leaves the read side empty.
    #[test]
    fn item_targets_are_writes_not_reads() {
        let evidence = clause_evidence(&set_clause(vec![assign(prop("g", "v"), Expr::Int(1))]));
        assert_eq!(evidence.props.reads, locs(&[]));
        assert_eq!(evidence.props.writes, locs(&[loc("g", named("v"))]));
    }

    /// A read-position dynamic bracket lowers to `Subscript`, a
    /// target-position one to `DynamicProperty` — both the any-key
    /// location of their variable (ADR-1066).
    #[test]
    fn dynamic_reads_and_writes_share_the_any_key_location() {
        let subscript = Expr::Subscript {
            expr: Box::new(var("g")),
            index: Box::new(Expr::String("v".to_string())),
        };
        let evidence = clause_evidence(&set_clause(vec![
            assign(prop("g", "w"), subscript),
            SetItem::Property {
                target: Expr::DynamicProperty {
                    expr: Box::new(var("g")),
                    key: Box::new(Expr::String("v".to_string())),
                },
                value: Expr::Int(1),
            },
        ]));
        assert_eq!(evidence.props.reads, locs(&[loc("g", any())]));
        assert_eq!(
            evidence.props.writes,
            locs(&[loc("g", named("w")), loc("g", any())])
        );
    }

    /// The whole-node read shapes (ADR-1066): the node-copy value of a
    /// whole-map `SET` and the registry's entity-state readers each
    /// read the any-key location of their variable — the first
    /// variable argument, whatever the call's arity — while the
    /// whole-map targets write it.
    #[test]
    fn whole_node_reads_track_the_any_key_form() {
        let clause = set_clause(vec![
            SetItem::ReplaceAll {
                target: var("h"),
                value: var("g"),
            },
            assign(
                prop("h", "x"),
                Expr::Function {
                    name: "property_exists".into(),
                    distinct: false,
                    args: vec![var("d"), Expr::String("v".to_string())],
                },
            ),
        ]);
        let evidence = clause_evidence(&clause);
        assert_eq!(
            evidence.props.reads,
            locs(&[loc("g", any()), loc("d", any())])
        );
        assert_eq!(
            evidence.props.writes,
            locs(&[loc("h", any()), loc("h", named("x"))])
        );
    }

    /// A map projection's items read their base variable's properties
    /// (ADR-1066) — the `.*` form the any-key location, a `.key` item
    /// its own key — while an explicit projection value arrives as its
    /// own child node through the walk.
    #[test]
    fn map_projection_items_read_the_base() {
        let evidence = clause_evidence(&set_clause(vec![assign(
            prop("g", "x"),
            Expr::MapProjection {
                expr: Box::new(var("g")),
                items: vec![
                    MapProjectionItem::Property {
                        key: SmallName::from_name("a"),
                    },
                    MapProjectionItem::AllProperties,
                    MapProjectionItem::KeyValue {
                        key: SmallName::from_name("k"),
                        value: prop("other", "p"),
                    },
                ],
            },
        )]));
        assert_eq!(
            evidence.props.reads,
            locs(&[
                loc("g", any()),
                loc("g", named("a")),
                loc("other", named("p"))
            ])
        );
        assert_eq!(evidence.props.writes, locs(&[loc("g", named("x"))]));
    }

    /// A `CREATE` pattern's payload keys are writes on its anchor, a
    /// parameter map the any-key form (ADR-1066) — and the payload's
    /// value expressions read whatever they name.
    #[test]
    fn create_payload_keys_write_the_anchor() {
        let pattern = |variable: &str, properties: Option<Expr>| relate_ir::PathPattern {
            nodes: vec![relate_ir::NodePattern {
                variable: Some(SmallName::from_name(variable)),
                labels: Vec::new(),
                label_expr: None,
                properties,
                prop_keys: Vec::new(),
                where_clause: None,
                force_scan: false,
            }],
            ..Default::default()
        };
        let evidence = clause_evidence(&Clause::Create {
            patterns: vec![
                pattern(
                    "n",
                    Some(Expr::Map(vec![("v".to_string(), prop("g", "x"))])),
                ),
                pattern("m", Some(Expr::Parameter("map".to_string()))),
                pattern("e", None),
            ],
            span: Default::default(),
        });
        assert_eq!(evidence.props.reads, locs(&[loc("g", named("x"))]));
        assert_eq!(
            evidence.props.writes,
            locs(&[loc("n", named("v")), loc("m", any())])
        );
    }

    /// A `FOREACH` body's writes land on its host's slot (the
    /// ADR-0748 attribution rule, property half): a `SET` inside the
    /// loop writes through the host clause's evidence.
    #[test]
    fn foreach_body_writes_land_on_the_host() {
        let evidence = clause_evidence(&Clause::Foreach {
            variable: SmallName::from_name("x"),
            list: Expr::List(vec![Expr::Int(1)]),
            clauses: vec![set_clause(vec![assign(prop("g", "v"), Expr::Int(1))])],
            span: Default::default(),
        });
        assert_eq!(evidence.props.writes, locs(&[loc("g", named("v"))]));
    }

    /// The any-key form matches every key of the same variable on
    /// either side, and nothing across variables (ADR-1066).
    #[test]
    fn any_key_matches_every_key_of_the_same_variable() {
        assert!(loc("g", named("v")).observes(&loc("g", named("v"))));
        assert!(loc("g", any()).observes(&loc("g", named("w"))));
        assert!(loc("g", named("v")).observes(&loc("g", any())));
        assert!(!loc("g", named("v")).observes(&loc("g", named("w"))));
        assert!(!loc("g", any()).observes(&loc("h", named("v"))));
    }

    fn names(items: &[&str]) -> HashSet<SmallName> {
        items
            .iter()
            .map(|name| SmallName::from_name(name))
            .collect()
    }

    fn delete_clause(targets: Vec<Expr>) -> Clause {
        Clause::Delete {
            detach: true,
            expressions: targets,
            span: Default::default(),
        }
    }

    fn label_set(target: Expr) -> SetItem {
        SetItem::Labels {
            target,
            labels: Vec::new(),
        }
    }

    /// A `DELETE` target names every variable its subtree may resolve
    /// through (ADR-1067): a plain variable, a computed target, a
    /// list.
    #[test]
    fn delete_targets_name_their_variables() {
        let evidence = clause_evidence(&delete_clause(vec![
            var("n"),
            Expr::Function {
                name: "coalesce".into(),
                distinct: false,
                args: vec![var("a"), prop("r", "w")],
            },
            Expr::List(vec![var("b"), var("c")]),
        ]));
        assert_eq!(evidence.entity.deletes, names(&["n", "a", "r", "b", "c"]));
    }

    /// A label item's target is the entity evidence's write half
    /// (ADR-1067): a hard write on its variable, for both the SET and
    /// the REMOVE spellings — and `raising_touches` folds the property
    /// walk's read half into the one touch vocabulary.
    #[test]
    fn label_targets_are_hard_writes_and_reads_raise() {
        let set = clause_evidence(&set_clause(vec![label_set(var("n"))]));
        let remove = clause_evidence(&Clause::Remove {
            items: vec![RemoveItem::Labels {
                target: var("n"),
                labels: Vec::new(),
            }],
            span: Default::default(),
        });
        for evidence in [set, remove] {
            assert_eq!(evidence.entity.hard_writes, names(&["n"]));
            assert_eq!(
                evidence.raising_touches().cloned().collect::<HashSet<_>>(),
                names(&["n"])
            );
        }
        let read = clause_evidence(&set_clause(vec![assign(prop("h", "x"), prop("g", "y"))]));
        assert_eq!(
            read.raising_touches().cloned().collect::<HashSet<_>>(),
            names(&["g"])
        );
        assert!(read.entity.hard_writes.is_empty());
    }

    /// A `CREATE` pattern's named node positions are hard writes, the
    /// lone-node and endpoint shapes swept alike (ADR-1067): a
    /// relationship's endpoints must load, and a named lone node's
    /// write is the same must-load family — an anonymous position names
    /// nothing.
    #[test]
    fn create_node_positions_are_hard_writes_named_or_endpoints() {
        let pattern = |nodes: &[&str], rels: usize| relate_ir::PathPattern {
            nodes: nodes
                .iter()
                .map(|name| relate_ir::NodePattern {
                    variable: Some(SmallName::from_name(name)),
                    ..relate_ir::NodePattern::anonymous()
                })
                .collect(),
            rels: vec![relate_ir::RelPattern::anonymous(); rels],
            ..Default::default()
        };
        let anonymous = relate_ir::PathPattern {
            nodes: vec![relate_ir::NodePattern::anonymous()],
            ..Default::default()
        };
        let lone = clause_evidence(&Clause::Create {
            patterns: vec![pattern(&["n"], 0)],
            span: Default::default(),
        });
        assert_eq!(lone.entity.hard_writes, names(&["n"]));
        let endpoints = clause_evidence(&Clause::Create {
            patterns: vec![pattern(&["a", "b"], 1), anonymous],
            span: Default::default(),
        });
        assert_eq!(endpoints.entity.hard_writes, names(&["a", "b"]));
    }
}
