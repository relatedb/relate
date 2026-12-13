//! Physical plan compilation from LogicalPlan AST (ADR-0914).

use relate_core::Value;
use relate_ir::{BinaryOp, Clause, Expr, PatternElement};
use relate_names::{NamedToken, SmallName, Token};
use relate_planner::LogicalPlan;

use super::plan::{LookupKey, PhysicalExpr, PhysicalOp, PhysicalPlan};
use crate::eval::bytecode::NodeBytecode;
use crate::eval::ValueScope;
use crate::graph::{Graph, SchemaSnapshot};

/// Attempt to lower a logical plan into an immutable cached physical execution plan.
/// Returns `None` cleanly for any unsupported shape, falling back to the existing
/// interpreter.
pub fn try_compile_physical(
    plan: &LogicalPlan,
    _graph: &Graph,
    schema: &SchemaSnapshot,
) -> Option<PhysicalPlan> {
    if crate::exec::plan_mutates_store(plan)
        || plan.next.is_some()
        || !plan.value_defs.is_empty()
        || !plan.union_all.is_empty()
        || plan.parts.len() != 1
        || plan.use_target.is_some()
    {
        return None;
    }
    let part = &plan.parts[0];
    if !part.value_defs.is_empty() {
        return None;
    }

    match part.clauses.as_slice() {
        [ret @ Clause::Return { .. }] => compile_case_a(ret),
        [Clause::Match {
            optional,
            patterns,
            where_clause,
            search,
            ..
        }, ret @ Clause::Return { .. }] => {
            if *optional || search.is_some() {
                return None;
            }
            compile_case_b(patterns, where_clause.as_ref(), ret, schema)
        }
        _ => None,
    }
}

fn compile_case_a(ret: &Clause) -> Option<PhysicalPlan> {
    let Clause::Return {
        distinct,
        group_by,
        items,
        order,
        skip,
        limit,
    } = ret
    else {
        return None;
    };
    if *distinct || group_by.is_some() || !order.is_empty() || items.is_empty() {
        return None;
    }
    let (skip_cnt, limit_cnt) = parse_page_bounds(skip.as_ref(), limit.as_ref())?;
    let mut phys_items = Vec::with_capacity(items.len());
    let mut columns = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        if matches!(it.expr, Expr::Star) || crate::eval::is_agg_expr(&it.expr) {
            return None;
        }
        columns.push(it.output_name(i));
        phys_items.push(lower_constant_expr(&it.expr)?);
    }
    let mut root = PhysicalOp::ConstantProject {
        items: phys_items.into_boxed_slice(),
    };
    if skip_cnt > 0 || limit_cnt.is_some() {
        root = PhysicalOp::Limit {
            input: Box::new(root),
            skip: skip_cnt,
            limit: limit_cnt,
        };
    }
    Some(PhysicalPlan {
        columns: columns.into(),
        root,
    })
}

fn compile_case_b(
    patterns: &[relate_ir::PathPattern],
    match_where: Option<&Expr>,
    ret: &Clause,
    schema: &SchemaSnapshot,
) -> Option<PhysicalPlan> {
    let Clause::Return {
        distinct,
        group_by,
        items,
        order,
        skip,
        limit,
    } = ret
    else {
        return None;
    };
    if *distinct
        || group_by.is_some()
        || !order.is_empty()
        || items.is_empty()
        || patterns.len() != 1
    {
        return None;
    }
    let pat = &patterns[0];
    if pat.variable.is_some()
        || pat.subpath_variable.is_some()
        || pat.length_variable.is_some()
        || pat.where_clause.is_some()
        || pat.has_path_level_gpm()
        || !pat.rels.is_empty()
        || pat.nodes.len() != 1
    {
        return None;
    }
    if !pat.elements.is_empty()
        && (pat.elements.len() != 1 || !matches!(&pat.elements[0], PatternElement::Node(_)))
    {
        return None;
    }

    let node = &pat.nodes[0];
    if !node.labels_serve_by_name() || node.labels.len() > 1 {
        return None;
    }
    let label_box: Option<Box<str>> = node
        .labels
        .first()
        .map(|l| l.0.to_string().into_boxed_str());
    let node_var = node.variable.as_ref();

    let (skip_cnt, limit_cnt) = parse_page_bounds(skip.as_ref(), limit.as_ref())?;

    // Extract property map entries
    let mut prop_entries: Vec<(NamedToken, &Expr)> = Vec::new();
    if let Some(props) = &node.properties {
        let Expr::Map(kvs) = props else {
            return None;
        };
        for (k, v) in kvs {
            let tok = node
                .prop_keys
                .iter()
                .find(|(name, _)| name == k.as_str())
                .map(|(_, t)| *t)
                .unwrap_or(Token::Unresolved);
            let named_tok: NamedToken = (SmallName::from(k.as_str()), tok);
            prop_entries.push((named_tok, v));
        }
    }

    // Collect WHERE conjuncts from node.where_clause and match_where
    let mut where_conjuncts: Vec<&Expr> = Vec::new();
    if let Some(w) = &node.where_clause {
        collect_conjuncts(w, &mut where_conjuncts);
    }
    if let Some(w) = match_where {
        collect_conjuncts(w, &mut where_conjuncts);
    }

    // Check if schema has a committed index matching (label, prop_key)
    let mut indexed_seek: Option<(Box<str>, Box<str>, LookupKey)> = None;
    if let Some(lbl) = label_box.as_deref() {
        // Try inline property entries first
        if let Some(pos) = prop_entries.iter().position(|(k, v)| {
            k.0.with_str(|prop| schema_has_index(schema, lbl, prop))
                && extract_lookup_key(v).is_some()
        }) {
            let (k, v) = prop_entries.remove(pos);
            let lookup = extract_lookup_key(v).expect("already checked Some");
            let key_str: Box<str> = k.0.to_string().into_boxed_str();
            indexed_seek = Some((lbl.into(), key_str, lookup));
        } else if let Some(var) = node_var {
            // Try top-level WHERE var.prop = literal / $param
            let var_name = var.to_string();
            if let Some(pos) = where_conjuncts.iter().position(|c| {
                if let Some((prop, _)) = is_var_prop_equality(c, &var_name) {
                    schema_has_index(schema, lbl, &prop)
                } else {
                    false
                }
            }) {
                let conjunct = where_conjuncts.remove(pos);
                let (prop, lookup) =
                    is_var_prop_equality(conjunct, &var_name).expect("already checked");
                indexed_seek = Some((lbl.into(), prop.into_boxed_str(), lookup));
            }
        }
    }

    let base_op = if let Some((lbl, key, lookup)) = indexed_seek {
        PhysicalOp::NodeIndexSeek {
            label: lbl,
            key,
            lookup,
            out_slot: 0,
        }
    } else {
        PhysicalOp::NodeScan {
            label: label_box,
            out_slot: 0,
        }
    };

    let filtered_op = if !prop_entries.is_empty() || !where_conjuncts.is_empty() {
        let code = NodeBytecode::compile_entries_and_exprs_in_scope(
            node_var,
            prop_entries,
            where_conjuncts,
            ValueScope::none(),
        )?;
        PhysicalOp::Filter {
            input: Box::new(base_op),
            slot: 0,
            predicate: code,
        }
    } else {
        base_op
    };

    let mut phys_items = Vec::with_capacity(items.len());
    let mut columns = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        if matches!(it.expr, Expr::Star) || crate::eval::is_agg_expr(&it.expr) {
            return None;
        }
        columns.push(it.output_name(i));
        phys_items.push(lower_node_expr(&it.expr, node_var));
    }

    let mut root = PhysicalOp::Project {
        input: Box::new(filtered_op),
        items: phys_items.into_boxed_slice(),
        slot_count: 1,
    };

    if skip_cnt > 0 || limit_cnt.is_some() {
        root = PhysicalOp::Limit {
            input: Box::new(root),
            skip: skip_cnt,
            limit: limit_cnt,
        };
    }

    Some(PhysicalPlan {
        columns: columns.into(),
        root,
    })
}

fn parse_page_bounds(skip: Option<&Expr>, limit: Option<&Expr>) -> Option<(usize, Option<usize>)> {
    let parse_bound = |e: Option<&Expr>| -> Option<Option<usize>> {
        match e {
            None => Some(None),
            Some(Expr::Int(i)) if *i >= 0 => Some(Some(*i as usize)),
            Some(Expr::RuntimeValue(Value::Int(i))) if *i >= 0 => Some(Some(*i as usize)),
            _ => None,
        }
    };
    let skip_cnt = parse_bound(skip)?.unwrap_or(0);
    let limit_cnt = parse_bound(limit)?;
    Some((skip_cnt, limit_cnt))
}

fn schema_has_index(schema: &SchemaSnapshot, label: &str, prop_key: &str) -> bool {
    schema
        .indexes
        .iter()
        .any(|idx| idx.label == label && idx.property == prop_key)
        || schema.constraints.iter().any(|c| {
            c.is_index_backed()
                && c.label == label
                && c.properties.len() == 1
                && c.properties[0] == prop_key
        })
}

fn collect_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            collect_conjuncts(left, out);
            collect_conjuncts(right, out);
        }
        other => out.push(other),
    }
}

fn is_var_prop_equality(expr: &Expr, var_name: &str) -> Option<(String, LookupKey)> {
    if let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = expr
    {
        if let Some(prop) = extract_prop_access(left, var_name) {
            if let Some(lookup) = extract_lookup_key(right) {
                return Some((prop, lookup));
            }
        }
        if let Some(prop) = extract_prop_access(right, var_name) {
            if let Some(lookup) = extract_lookup_key(left) {
                return Some((prop, lookup));
            }
        }
    }
    None
}

fn extract_prop_access(expr: &Expr, var_name: &str) -> Option<String> {
    if let Expr::Property {
        expr: inner, key, ..
    } = expr
    {
        if let Expr::Variable(v) = inner.as_ref() {
            if v == var_name {
                return Some(key.to_string());
            }
        }
    }
    None
}

fn extract_lookup_key(expr: &Expr) -> Option<LookupKey> {
    match expr {
        Expr::RuntimeValue(val) => Some(LookupKey::Literal(val.clone())),
        Expr::Null => Some(LookupKey::Literal(Value::Null)),
        Expr::Bool(b) => Some(LookupKey::Literal(Value::Bool(*b))),
        Expr::Int(i) => Some(LookupKey::Literal(Value::Int(*i))),
        Expr::Float(f) => Some(LookupKey::Literal(Value::Float(*f))),
        Expr::String(s) => Some(LookupKey::Literal(Value::String(s.as_str().into()))),
        Expr::Parameter(name) => Some(LookupKey::Param(name.as_str().into())),
        _ => None,
    }
}

fn lower_constant_expr(expr: &Expr) -> Option<PhysicalExpr> {
    match expr {
        Expr::RuntimeValue(val) => Some(PhysicalExpr::Literal(val.clone())),
        Expr::Null => Some(PhysicalExpr::Literal(Value::Null)),
        Expr::Bool(b) => Some(PhysicalExpr::Literal(Value::Bool(*b))),
        Expr::Int(i) => Some(PhysicalExpr::Literal(Value::Int(*i))),
        Expr::Float(f) => Some(PhysicalExpr::Literal(Value::Float(*f))),
        Expr::String(s) => Some(PhysicalExpr::Literal(Value::String(s.as_str().into()))),
        Expr::Parameter(name) => Some(PhysicalExpr::Param(name.as_str().into())),
        other => Some(PhysicalExpr::General {
            expr: other.clone(),
            bindings: Box::new([]),
        }),
    }
}

fn lower_node_expr(expr: &Expr, node_var: Option<&SmallName>) -> PhysicalExpr {
    match expr {
        Expr::RuntimeValue(val) => PhysicalExpr::Literal(val.clone()),
        Expr::Null => PhysicalExpr::Literal(Value::Null),
        Expr::Bool(b) => PhysicalExpr::Literal(Value::Bool(*b)),
        Expr::Int(i) => PhysicalExpr::Literal(Value::Int(*i)),
        Expr::Float(f) => PhysicalExpr::Literal(Value::Float(*f)),
        Expr::String(s) => PhysicalExpr::Literal(Value::String(s.as_str().into())),
        Expr::Parameter(name) => PhysicalExpr::Param(name.as_str().into()),
        Expr::Variable(v) if node_var.is_some_and(|nv| nv == v) => PhysicalExpr::NodeSlot(0),
        Expr::Property {
            expr: inner,
            key,
            key_id,
        } => {
            if let Expr::Variable(v) = inner.as_ref() {
                if node_var.is_some_and(|nv| nv == v) {
                    return PhysicalExpr::NodeProp {
                        slot: 0,
                        key: (key.clone(), *key_id),
                    };
                }
            }
            let bindings = node_var.map_or_else(
                || Box::new([]) as Box<[(Box<str>, u16)]>,
                |nv| Box::new([(nv.to_string().into_boxed_str(), 0)]),
            );
            PhysicalExpr::General {
                expr: expr.clone(),
                bindings,
            }
        }
        other => {
            let bindings = node_var.map_or_else(
                || Box::new([]) as Box<[(Box<str>, u16)]>,
                |nv| Box::new([(nv.to_string().into_boxed_str(), 0)]),
            );
            PhysicalExpr::General {
                expr: other.clone(),
                bindings,
            }
        }
    }
}
