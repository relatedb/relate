//! Flat stack-based bytecode evaluator for single-node predicates (ADR-0720).
//!
//! Compiles arbitrary boolean combinations (`AND`, `OR`, `NOT`), comparisons
//! (`relate_ir::is_pred_op`, including mirrored comparisons and two-property
//! comparisons on the same node), null checks (`IS [NOT] NULL`), and
//! multi-entry property maps over a single node variable into a flat
//! `Vec<Op>` program. Row-invariant bounds are evaluated lazily once per stage
//! on the first candidate that reaches the program, and a stage-owned
//! `Vec<Value>` stack is reused across candidates (zero per-candidate stack
//! allocation). Every binary and unary operation delegates to the canonical
//! `eval::binary_pure` and `eval::unary` implementations.

use std::borrow::Cow;

use relate_core::{NodeId, Result, Value};
use relate_ir::{is_pred_op, var_prop_named, BinaryOp, Expr, UnaryOp};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::{
    binary_pure, bound_is_row_invariant, eval, flip_cmp, predicate_value_holds, unary,
};
use crate::row::Row;

/// Maximum instruction count admitted by a single compiled node predicate.
/// Expressions exceeding this budget decline cleanly to the general walker.
const MAX_BYTECODE_OPS: usize = 512;

/// Maximum AST recursion depth admitted during bytecode compilation.
/// Deeply nested expressions decline cleanly to the general walker.
const MAX_BYTECODE_DEPTH: usize = 32;

/// One instruction of a single-node predicate program.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// Push `graph.node_prop_resolved(node, &keys[idx]).unwrap_or(Value::Null)`.
    LoadProp(u16),
    /// Push `prepared_consts[idx].clone()`.
    LoadConst(u16),
    /// Pop `(lhs, rhs)` and push `binary_pure(op, lhs, rhs)?`.
    Binary(BinaryOp),
    /// Pop `v` and push `unary(op, v)?`.
    Unary(UnaryOp),
}

/// A compiled single-node predicate program over one variable.
#[derive(Clone, Debug)]
pub(crate) struct NodeBytecode {
    ops: Vec<Op>,
    keys: Vec<NamedToken>,
    consts: Vec<Expr>,
}

/// Stage-prepared state for [`NodeBytecode`]: structurally paired with its
/// bytecode program, holding once-evaluated row-invariant constants plus a
/// reusable evaluation stack.
pub(crate) struct PreparedBytecode<'a> {
    code: Cow<'a, NodeBytecode>,
    consts: Vec<Value>,
    stack: Vec<Value>,
}

enum Operand<'e> {
    Prop(NamedToken),
    Bound(&'e Expr),
}

fn operand<'e>(var: &SmallName, expr: &'e Expr) -> Option<Operand<'e>> {
    if let Some((v, key)) = var_prop_named(expr) {
        if v == var {
            Some(Operand::Prop(key))
        } else {
            None
        }
    } else if bound_is_row_invariant(expr) {
        Some(Operand::Bound(expr))
    } else {
        None
    }
}

impl NodeBytecode {
    /// Compile a list of `(key, value)` property-map equality entries plus
    /// optional additional conjuncts (all over `var`) into one [`NodeBytecode`].
    ///
    /// `var` may be `None` when the node pattern is anonymous and only
    /// property-map entries are present; if any `conjuncts` are supplied
    /// without a variable name, compilation declines (`None`).
    pub(crate) fn compile_entries_and_exprs<'a>(
        var: Option<&SmallName>,
        entries: impl IntoIterator<Item = (NamedToken, &'a Expr)>,
        conjuncts: impl IntoIterator<Item = &'a Expr>,
    ) -> Option<Self> {
        let mut code = Self {
            ops: Vec::new(),
            keys: Vec::new(),
            consts: Vec::new(),
        };
        let mut count = 0usize;
        for (key, value) in entries {
            code.emit_prop_cmp(key, BinaryOp::Eq, value)?;
            code.chain_and(&mut count)?;
        }
        for expr in conjuncts {
            let var = var?;
            code.emit_bool(var, expr, 0)?;
            code.chain_and(&mut count)?;
        }
        (count > 0).then_some(code)
    }

    fn prepare_parts(&self, ctx: ExecCtx<'_>) -> Result<(Vec<Value>, Vec<Value>)> {
        let empty = Row::new();
        let mut consts = Vec::with_capacity(self.consts.len());
        for expr in &self.consts {
            consts.push(eval(ctx.graph, &empty, expr, ctx.params)?);
        }
        Ok((consts, Vec::with_capacity(8)))
    }

    /// Lazily evaluate all row-invariant constant operands once per stage.
    pub(crate) fn prepare(&self, ctx: ExecCtx<'_>) -> Result<PreparedBytecode<'_>> {
        let (consts, stack) = self.prepare_parts(ctx)?;
        Ok(PreparedBytecode {
            code: Cow::Borrowed(self),
            consts,
            stack,
        })
    }

    /// Prepare a stage-owned [`PreparedBytecode`] directly from an owned [`NodeBytecode`].
    pub(crate) fn prepare_owned(self, ctx: ExecCtx<'_>) -> Result<PreparedBytecode<'static>> {
        let (consts, stack) = self.prepare_parts(ctx)?;
        Ok(PreparedBytecode {
            code: Cow::Owned(self),
            consts,
            stack,
        })
    }

    fn push_op(&mut self, op: Op) -> Option<()> {
        if self.ops.len() >= MAX_BYTECODE_OPS {
            return None;
        }
        self.ops.push(op);
        Some(())
    }

    fn chain_and(&mut self, count: &mut usize) -> Option<()> {
        if *count > 0 {
            self.push_op(Op::Binary(BinaryOp::And))?;
        }
        *count += 1;
        Some(())
    }

    fn intern_key(&mut self, key: NamedToken) -> Option<u16> {
        if let Some(pos) = self.keys.iter().position(|(name, _)| *name == key.0) {
            return Some(u16::try_from(pos).expect("keys length is bounded by u16::MAX on push"));
        }
        let idx = u16::try_from(self.keys.len()).ok()?;
        self.keys.push(key);
        Some(idx)
    }

    fn push_const(&mut self, expr: Expr) -> Option<u16> {
        let idx = u16::try_from(self.consts.len()).ok()?;
        self.consts.push(expr);
        Some(idx)
    }

    fn emit_prop_cmp(&mut self, key: NamedToken, op: BinaryOp, bound: &Expr) -> Option<()> {
        if !bound_is_row_invariant(bound) {
            return None;
        }
        let k = self.intern_key(key)?;
        let c = self.push_const(bound.clone())?;
        self.push_op(Op::LoadProp(k))?;
        self.push_op(Op::LoadConst(c))?;
        self.push_op(Op::Binary(op))
    }

    fn emit_bool(&mut self, var: &SmallName, expr: &Expr, depth: usize) -> Option<()> {
        if depth >= MAX_BYTECODE_DEPTH {
            return None;
        }
        match expr {
            Expr::Binary {
                op: op @ (BinaryOp::And | BinaryOp::Or),
                left,
                right,
            } => {
                self.emit_bool(var, left, depth + 1)?;
                self.emit_bool(var, right, depth + 1)?;
                self.push_op(Op::Binary(*op))
            }
            Expr::Unary {
                op: UnaryOp::Not,
                expr: inner,
            } => {
                self.emit_bool(var, inner, depth + 1)?;
                self.push_op(Op::Unary(UnaryOp::Not))
            }
            Expr::Unary {
                op: op @ (UnaryOp::IsNull | UnaryOp::IsNotNull),
                expr: inner,
            } => {
                let (v, key) = var_prop_named(inner)?;
                if v != var {
                    return None;
                }
                let k = self.intern_key(key)?;
                self.push_op(Op::LoadProp(k))?;
                self.push_op(Op::Unary(*op))
            }
            Expr::Binary { op, left, right } if is_pred_op(*op) => {
                match (operand(var, left)?, operand(var, right)?) {
                    (Operand::Prop(lk), Operand::Prop(rk)) => {
                        let lk_idx = self.intern_key(lk)?;
                        let rk_idx = self.intern_key(rk)?;
                        self.push_op(Op::LoadProp(lk_idx))?;
                        self.push_op(Op::LoadProp(rk_idx))?;
                        self.push_op(Op::Binary(*op))
                    }
                    (Operand::Prop(k), Operand::Bound(b)) => self.emit_prop_cmp(k, *op, b),
                    (Operand::Bound(b), Operand::Prop(k)) => {
                        let oriented_op = flip_cmp(*op)?;
                        self.emit_prop_cmp(k, oriented_op, b)
                    }
                    (Operand::Bound(_), Operand::Bound(_)) => None,
                }
            }
            _ => None,
        }
    }
}

impl PreparedBytecode<'_> {
    /// Evaluate the compiled predicate against `node`, returning `true` iff
    /// the three-valued result holds under [`predicate_value_holds`].
    pub(crate) fn admits(&mut self, ctx: ExecCtx<'_>, node: NodeId) -> Result<bool> {
        let stack = &mut self.stack;
        stack.clear();
        for &op in &self.code.ops {
            match op {
                Op::LoadProp(idx) => {
                    let key = &self.code.keys[idx as usize];
                    let val = ctx
                        .graph
                        .node_prop_resolved(node, key)
                        .unwrap_or(Value::Null);
                    stack.push(val);
                }
                Op::LoadConst(idx) => {
                    stack.push(self.consts[idx as usize].clone());
                }
                Op::Binary(bin_op) => {
                    let rhs = stack.pop().expect("bytecode stack underflow (rhs)");
                    let lhs = stack.pop().expect("bytecode stack underflow (lhs)");
                    stack.push(binary_pure(bin_op, lhs, rhs)?);
                }
                Op::Unary(un_op) => {
                    let v = stack.pop().expect("bytecode stack underflow (unary)");
                    stack.push(unary(un_op, v)?);
                }
            }
        }
        let top = stack
            .pop()
            .expect("compiled bytecode program must leave a result on the stack");
        predicate_value_holds(&top)
    }
}
