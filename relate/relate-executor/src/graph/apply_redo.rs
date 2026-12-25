use super::*;
use crate::redo::PullKind;

#[derive(Clone, Copy)]
enum ReplayClose {
    Commit,
    Abort,
}

struct ReplayGuard<'a> {
    graph: &'a Graph,
    commit_ts: u64,
    close: ReplayClose,
}

impl<'a> ReplayGuard<'a> {
    fn enter(graph: &'a Graph, commit_ts: u64) -> Result<Self> {
        graph.begin_replay(commit_ts)?;
        Ok(Self {
            graph,
            commit_ts,
            close: ReplayClose::Abort,
        })
    }

    fn commit(mut self) {
        self.close = ReplayClose::Commit;
    }
}

impl Drop for ReplayGuard<'_> {
    fn drop(&mut self) {
        match self.close {
            ReplayClose::Commit => self.graph.end_write(self.commit_ts),
            ReplayClose::Abort => self.graph.abort_write_at(self.commit_ts),
        }
    }
}

impl Graph {
    pub fn apply_redo(&self, ops: Vec<RedoOp>, commit_ts: u64) -> Result<()> {
        self.validate_redo_applicability(&ops, commit_ts)?;
        self.apply_redo_inner(ops, commit_ts, None)
    }

    /// Apply preflighted `ops` at `commit_ts` and, when `pin` is `Some`,
    /// advance that snapshot pin to `commit_ts` right after publication and
    /// before commit-time relationship and label reclamation.
    ///
    /// Internal commit-pipeline seam: the caller must already have validated
    /// the group with [`Graph::validate_redo_group_applicability`] under the
    /// WAL mutex and publication boundary, and any caller passing `Some(pin)`
    /// (`CALL … IN TRANSACTIONS`) must rebase its `WriteScratch::snapshot_ts`
    /// to `commit_ts` before any further read.
    #[doc(hidden)]
    pub fn apply_redo_preflighted(
        &self,
        ops: Vec<RedoOp>,
        commit_ts: u64,
        pin: Option<PinHandle>,
    ) -> Result<()> {
        // Group ops were already validated before WAL append under the WAL
        // mutex and publication lock; re-check only that `commit_ts` still
        // advances and that the pin handle is live.
        redo_preflight::check_commit_ts_advances(commit_ts, self.commit_ts())?;
        if let Some(pin) = pin {
            self.validate_pin_advance(pin)?;
        }
        self.apply_redo_inner(ops, commit_ts, pin)
    }

    /// Replay historical WAL under the old admission policy, preserving unknown
    /// enforcement as legacy rather than inventing a typed checkpoint image.
    #[doc(hidden)]
    pub fn apply_replayed_redo(&self, ops: Vec<RedoOp>, commit_ts: u64) -> Result<()> {
        self.validate_legacy_redo(&ops, commit_ts)?;
        let legacy_created = ops
            .iter()
            .any(|op| matches!(op, RedoOp::CreateConstraint { .. }));
        self.apply_redo_inner(ops, commit_ts, None)?;
        if legacy_created {
            self.mark_legacy_unenforced();
        }
        Ok(())
    }

    fn apply_redo_inner(
        &self,
        ops: Vec<RedoOp>,
        commit_ts: u64,
        advance_pin: Option<PinHandle>,
    ) -> Result<()> {
        let guard = ReplayGuard::enter(self, commit_ts)?;
        // ADR-0850: the commit's relationship deletes are collected for
        // the reclaim pass below. Replay takes it too: a replayed
        // delete's chain is dead at the replay's own horizon, and
        // reclaiming it keeps a WAL-replayed adjacency identical to the
        // live writer's (and to a checkpoint rebuild's).
        let mut deleted = Vec::new();
        let mut touched_nodes = Vec::new();
        let mut touched_rels = Vec::new();
        let mut iter = ops.into_iter().peekable();
        while let Some(op) = iter.next() {
            match op {
                RedoOp::CreateNode {
                    id,
                    labels,
                    properties,
                } => {
                    // Move the typed fields in — the caller consumed the WAL
                    // borrow before apply, so no clone is needed (ADR-0078).
                    self.install_node(
                        id,
                        std::sync::Arc::unwrap_or_clone(labels),
                        std::sync::Arc::unwrap_or_clone(properties).into(),
                    )?;
                }
                RedoOp::CreateRel {
                    id,
                    start,
                    end,
                    rel_type,
                    properties,
                } => {
                    self.install_rel(
                        id,
                        start,
                        end,
                        rel_type,
                        std::sync::Arc::unwrap_or_clone(properties).into(),
                    )?;
                }
                RedoOp::DeleteNode { id } => {
                    self.delete_node(id, true)?;
                    self.drop_pull_identity(PullKind::Node, id);
                    touched_nodes.push(id);
                }
                RedoOp::DeleteRel { id } => {
                    self.delete_rel(id);
                    self.drop_pull_identity(PullKind::Rel, id);
                    deleted.push(id);
                    touched_rels.push(id);
                }
                RedoOp::SetNodeProp { id, key, value } => {
                    self.apply_node_prop_run(id, key, value, &mut iter)?;
                    touched_nodes.push(id);
                }
                RedoOp::RemoveNodeProp { id, key } => {
                    self.apply_node_prop_run(id, key, Value::Null, &mut iter)?;
                    touched_nodes.push(id);
                }
                RedoOp::SetRelProp { id, key, value } => {
                    self.apply_rel_prop_run(id, key, value, &mut iter)?;
                    touched_rels.push(id);
                }
                RedoOp::RemoveRelProp { id, key } => {
                    self.apply_rel_prop_run(id, key, Value::Null, &mut iter)?;
                    touched_rels.push(id);
                }
                RedoOp::AddLabels { id, labels } => {
                    self.add_labels(id, &labels);
                    touched_nodes.push(id);
                }
                RedoOp::RemoveLabels { id, labels } => {
                    self.remove_labels(id, &labels);
                    touched_nodes.push(id);
                }
                RedoOp::CreateIndex {
                    name,
                    label,
                    property,
                } => {
                    // ADR-0687: schema DDL moves the full-invalidation
                    // epoch — no token footprint describes an index.
                    self.note_schema_change();
                    self.install_named_index(IndexDef {
                        name,
                        label,
                        property,
                    })?;
                }
                RedoOp::DropIndex { name } => {
                    self.note_schema_change();
                    self.drop_named_index(&name);
                }
                RedoOp::CreateConstraint {
                    name,
                    relationship,
                    label,
                    properties,
                    kind,
                    property_type,
                    enforced_label,
                } => {
                    self.note_schema_change();
                    self.apply_create_constraint(ConstraintDef {
                        name,
                        relationship,
                        label,
                        properties,
                        kind,
                        property_type,
                        enforced_label,
                    })?
                }
                RedoOp::DropConstraint { name } => {
                    self.note_schema_change();
                    self.drop_named_constraint(&name);
                }
                RedoOp::CatalogDerivedConstraint { constraint } => {
                    self.note_schema_change();
                    if let Some(enforced) = &constraint.enforced_label {
                        // An enforced label is always a node label (even on a
                        // relationship constraint, `sourceLabel`/`targetLabel`
                        // name the endpoint's label).
                        self.record_schema_names(false, std::iter::once(enforced.clone()));
                    }
                    if self
                        .catalog
                        .lock()
                        .unwrap()
                        .constraints
                        .get(&constraint.name)
                        .is_some_and(|def| matching_enforced_label(def, &constraint))
                    {
                        self.legacy_unenforced
                            .lock()
                            .unwrap()
                            .remove(&constraint.name);
                    }
                    self.theater
                        .lock()
                        .unwrap()
                        .derived_constraints
                        .insert(constraint.name.clone(), constraint);
                    self.invalidate_schema_snapshot();
                    // No install here: the load-bearing invariant is that
                    // no durable image carries a uniqueness kind in this
                    // record. Witness 1: its only production constructor
                    // (the CREATE CONSTRAINT push) is gated on
                    // `enforced_label`. Witness 2: the parser sets that
                    // field only on `nodeLabelExistence` /
                    // `sourceLabelExistence` / `targetLabelExistence`.
                    // Derived uniqueness reachable via `SetCurrentGraphType`
                    // is the theater half of `uniqueness_specs`;
                    // `rebuild_constraint_keys` covers it.
                }
                RedoOp::CatalogIndexDetail {
                    name,
                    detail,
                    options,
                } => {
                    // Decode before mutating: a corrupted op is an error,
                    // never a silently dropped index detail/options entry.
                    let options = redo::props_from_json(&options)?;
                    self.note_schema_change();
                    self.install_index_detail(name, detail, options);
                }
                RedoOp::PutDatabase {
                    name,
                    language,
                    composite,
                } => {
                    // ADR-0276: the databases catalog is store-level,
                    // shared by every namespace graph; per the ADR-0116 §8
                    // invariants only the fixed namespaces are kept,
                    // replayed entries for other names are ignored.
                    self.databases().put_database(&name, language, composite);
                }
                RedoOp::DropDatabase { .. } => {
                    // ADR-0116 §1/§8: the fixed namespaces cannot be
                    // dropped, and the `Namespace`-keyed catalog can only
                    // ever hold them, so a legacy `DROP DATABASE` redo is
                    // a no-op.
                }
                RedoOp::PutGraphType { name, body } => {
                    self.note_schema_change();
                    self.theater.lock().unwrap().graph_types.insert(name, body);
                    self.invalidate_schema_snapshot();
                }
                RedoOp::SetCurrentGraphType { body } => {
                    self.note_schema_change();
                    self.apply_current_graph_type(&body)?
                }
                RedoOp::PullIdentityPut {
                    source,
                    kind,
                    remote_id,
                    local_id,
                } => {
                    self.pull_identity_put(source, kind, remote_id, local_id);
                }
                RedoOp::OntologySet { .. } | RedoOp::OntologyDrop { .. } => {
                    // ADR-0120 §2/§3: store-level ops; they carry no graph
                    // mutation. The document lives with the store layer —
                    // no graph is derived from it (ADR-0229 §3) — so replay
                    // is a deliberate no-op here.
                }
            }
        }
        guard.commit();
        // Defer any pin-advance error until after both reclaim passes finish so
        // commit-time deletes and label suspects are still drained before
        // surfacing the failure (ADR-0595, ADR-0850).
        let pin_result = advance_pin.map_or(Ok(()), |pin| self.pin_slots.advance(pin, commit_ts));
        self.reclaim_commit_tail(
            &deleted,
            super::reclaim::TouchedEntities {
                commit_ts,
                nodes: &touched_nodes,
                rels: &touched_rels,
            },
        );
        pin_result
    }

    fn apply_node_prop_run(
        &self,
        id: NodeId,
        first_key: String,
        first_value: Value,
        iter: &mut std::iter::Peekable<std::vec::IntoIter<RedoOp>>,
    ) -> Result<()> {
        match take_prop_run(
            first_key,
            first_value,
            iter,
            |op| {
                matches!(
                    op,
                    RedoOp::SetNodeProp { id: next, .. } | RedoOp::RemoveNodeProp { id: next, .. }
                    if *next == id
                )
            },
            |op| match op {
                RedoOp::SetNodeProp { key, value, .. } => (key, value),
                RedoOp::RemoveNodeProp { key, .. } => (key, Value::Null),
                _ => unreachable!(),
            },
        ) {
            PropRun::Single(key, value) => self.set_property_node(id, &key, value),
            PropRun::Batch(batch) => self.apply_node_prop_batch(id, batch),
        }
    }

    fn apply_rel_prop_run(
        &self,
        id: RelId,
        first_key: String,
        first_value: Value,
        iter: &mut std::iter::Peekable<std::vec::IntoIter<RedoOp>>,
    ) -> Result<()> {
        match take_prop_run(
            first_key,
            first_value,
            iter,
            |op| {
                matches!(
                    op,
                    RedoOp::SetRelProp { id: next, .. } | RedoOp::RemoveRelProp { id: next, .. }
                    if *next == id
                )
            },
            |op| match op {
                RedoOp::SetRelProp { key, value, .. } => (key, value),
                RedoOp::RemoveRelProp { key, .. } => (key, Value::Null),
                _ => unreachable!(),
            },
        ) {
            PropRun::Single(key, value) => self.set_property_rel(id, &key, value),
            PropRun::Batch(batch) => self.apply_rel_prop_batch(id, batch),
        }
    }
}

enum PropRun {
    Single(String, Value),
    Batch(Vec<(String, Value)>),
}

/// If the next op in `iter` satisfies `same_entity`, drain the whole
/// consecutive run into `PropRun::Batch` starting with `(first_key, first_value)`.
/// Returns `PropRun::Single` for a singleton op so the caller skips allocating a `Vec`.
fn take_prop_run(
    first_key: String,
    first_value: Value,
    iter: &mut std::iter::Peekable<std::vec::IntoIter<RedoOp>>,
    same_entity: impl Fn(&RedoOp) -> bool,
    unpack: impl Fn(RedoOp) -> (String, Value),
) -> PropRun {
    if !iter.peek().is_some_and(&same_entity) {
        return PropRun::Single(first_key, first_value);
    }
    let mut batch = vec![(first_key, first_value)];
    while let Some(op) = iter.next_if(&same_entity) {
        batch.push(unpack(op));
    }
    PropRun::Batch(batch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_redo_grouped_node_prop_ops_match_per_op_state_and_charge() {
        let seed = || {
            let g = Graph::default();
            g.apply_redo(
                vec![
                    RedoOp::CreateIndex {
                        name: "idx_p_a".into(),
                        label: "Person".into(),
                        property: "a".into(),
                    },
                    RedoOp::CreateIndex {
                        name: "idx_p_b".into(),
                        label: "Person".into(),
                        property: "b".into(),
                    },
                    RedoOp::CreateNode {
                        id: 1,
                        labels: std::sync::Arc::new(vec!["Person".into()]),
                        properties: relate_core::PropertyMap::share(BTreeMap::from([
                            ("a".into(), Value::Int(1)),
                            ("keep".into(), Value::String("old".into())),
                            ("drop_me".into(), Value::Bool(true)),
                        ])),
                    },
                ],
                1,
            )
            .unwrap();
            g
        };

        let prop_ops = vec![
            RedoOp::set_node_prop(1, "a".into(), Value::Int(2)),
            RedoOp::set_node_prop(1, "a".into(), Value::String("two".into())),
            RedoOp::set_node_prop(1, "b".into(), Value::Int(42)),
            RedoOp::remove_node_prop(1, "drop_me".into()),
            RedoOp::remove_node_prop(1, "never_existed".into()),
            RedoOp::set_node_prop(1, "keep".into(), Value::Null),
            RedoOp::set_node_prop(1, "c".into(), Value::Int(7)),
        ];

        let batched = seed();
        batched.apply_redo(prop_ops.clone(), 2).unwrap();

        let per_op = seed();
        for (i, op) in prop_ops.into_iter().enumerate() {
            per_op.apply_redo(vec![op], 2 + i as u64).unwrap();
        }

        let bn = batched.node(1).unwrap();
        let pn = per_op.node(1).unwrap();
        assert_eq!(bn.properties(), pn.properties());
        assert_eq!(bn.labels(), pn.labels());
        let person = vec!["Person".to_string()];
        let lookup_a = BTreeMap::from([("a".to_string(), Value::String("two".into()))]);
        let lookup_b = BTreeMap::from([("b".to_string(), Value::Int(42))]);
        assert_eq!(
            batched.lookup_nodes(&person, &lookup_a),
            per_op.lookup_nodes(&person, &lookup_a),
        );
        assert_eq!(
            batched.lookup_nodes(&person, &lookup_b),
            per_op.lookup_nodes(&person, &lookup_b),
        );
        assert_eq!(batched.dirty_node_ids(), per_op.dirty_node_ids());
        assert_eq!(batched.accounted_bytes(), per_op.accounted_bytes());
        assert_eq!(
            batched.stats.lock().unwrap().properties_set,
            per_op.stats.lock().unwrap().properties_set,
        );
    }

    #[test]
    fn apply_redo_grouped_rel_prop_ops_match_per_op_state_and_charge() {
        let seed = || {
            let g = Graph::default();
            g.apply_redo(
                vec![
                    RedoOp::CreateNode {
                        id: 1,
                        labels: std::sync::Arc::new(vec!["Person".into()]),
                        properties: relate_core::PropertyMap::share(BTreeMap::new()),
                    },
                    RedoOp::CreateNode {
                        id: 2,
                        labels: std::sync::Arc::new(vec!["Person".into()]),
                        properties: relate_core::PropertyMap::share(BTreeMap::new()),
                    },
                    RedoOp::CreateRel {
                        id: 10,
                        start: 1,
                        end: 2,
                        rel_type: "KNOWS".into(),
                        properties: relate_core::PropertyMap::share(BTreeMap::from([
                            ("weight".into(), Value::Int(1)),
                            ("ts".into(), Value::Int(100)),
                            ("drop_me".into(), Value::String("bye".into())),
                        ])),
                    },
                ],
                1,
            )
            .unwrap();
            g
        };

        let prop_ops = vec![
            RedoOp::set_rel_prop(10, "weight".into(), Value::Int(5)),
            RedoOp::set_rel_prop(10, "ts".into(), Value::Int(200)),
            RedoOp::remove_rel_prop(10, "drop_me".into()),
            RedoOp::remove_rel_prop(10, "absent".into()),
            RedoOp::set_rel_prop(10, "note".into(), Value::String("ok".into())),
            RedoOp::set_rel_prop(10, "weight".into(), Value::Null),
        ];

        let batched = seed();
        batched.apply_redo(prop_ops.clone(), 2).unwrap();

        let per_op = seed();
        for (i, op) in prop_ops.into_iter().enumerate() {
            per_op.apply_redo(vec![op], 2 + i as u64).unwrap();
        }

        let br = batched.rel(10).unwrap();
        let pr = per_op.rel(10).unwrap();
        assert_eq!(br.properties(), pr.properties());
        assert_eq!(batched.dirty_rel_ids(), per_op.dirty_rel_ids());
        assert_eq!(batched.accounted_bytes(), per_op.accounted_bytes());
        assert_eq!(
            batched.stats.lock().unwrap().properties_set,
            per_op.stats.lock().unwrap().properties_set,
        );
    }

    #[test]
    fn apply_redo_grouped_prop_ops_on_missing_entity_is_noop() {
        let g = Graph::default();
        g.apply_redo(
            vec![
                RedoOp::set_node_prop(99, "a".into(), Value::Int(1)),
                RedoOp::set_node_prop(99, "b".into(), Value::Int(2)),
                RedoOp::remove_node_prop(99, "a".into()),
                RedoOp::set_rel_prop(88, "x".into(), Value::Int(3)),
                RedoOp::remove_rel_prop(88, "x".into()),
            ],
            1,
        )
        .unwrap();
        assert!(g.node(99).is_none());
        assert!(g.rel(88).is_none());
    }
}
