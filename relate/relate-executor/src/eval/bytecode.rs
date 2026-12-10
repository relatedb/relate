//! Flat stack-based bytecode evaluator for single-node predicates (ADR-0720).
//!
//! Compiles arbitrary boolean combinations (`AND`, `OR`, `NOT`), comparisons
//! (`relate_ir::is_pred_op`, including mirrored comparisons and two-property
//! comparisons on the same node), null checks (`IS [NOT] NULL`), and
//! multi-entry property maps over a single node variable into a flat
//! `Vec<Op>` program. Row-invariant bounds are evaluated lazily once per stage,
//! when the first `LoadConst` that reads one is reached (a left operand that
//! decides every row never evaluates, and so never raises, the bound behind
//! it), and a stage-owned
//! `Vec<Value>` stack is reused across candidates (zero per-candidate stack
//! allocation). Every binary and unary operation delegates to the canonical
//! `eval::binary_pure` and `eval::unary` implementations.

use std::borrow::Cow;

use relate_core::{CancelToken, NodeId, Result, Value};
use relate_ir::{is_pred_op, var_prop_named, BinaryOp, Expr, UnaryOp};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::ValueScope;
use crate::eval::{binary_pure, eval, flip_cmp, left_decides};
use crate::eval::{predicate_value_holds, unary};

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
    /// Push `consts[idx]`, evaluating that row-invariant bound on first use.
    LoadConst(u16),
    /// Pop `(lhs, rhs)` and push `binary_pure(op, lhs, rhs)?`.
    Binary(BinaryOp),
    /// Pop `v` and push `unary(op, v)?`.
    Unary(UnaryOp),
    /// `fold(node.key) = fold(<row-invariant bound>)` (REL8-2218), the
    /// case-mapping idiom (`tolower`/`toLower`/`toupper`): push the
    /// allocation-free folded equality of the property at `keys[key]`
    /// against the bound at `consts[bound]` — null on a null, the string
    /// functions' own type error on a non-string, no per-row string
    /// materialization. One fused instruction: no stack traffic.
    /// ADR-0720's bespoke-rung questions, answered here: (a) the general
    /// evaluator cannot express it without materializing both sides per
    /// row — the transform allocates by signature; (b) it subsumes the
    /// walker's per-row `to_lowercase`/`to_uppercase` builds for every
    /// case-insensitive equality, the whole idiom class.
    CaseFoldEq {
        key: u16,
        bound: u16,
        fold: crate::eval::string::CaseFold,
    },
    /// `AND`/`OR` short-circuit: when the left operand on top of the stack
    /// decides the result (false for `AND`, true for `OR` — never null),
    /// replace it with that boolean and jump to the instruction at the
    /// target index (at most `ops.len()`, the compiler's invariant),
    /// skipping the right operand and the combining `Binary`; otherwise
    /// leave it for the right operand to combine with.
    JumpIfDecided { decisive: bool, target: u16 },
}

/// A compiled single-node predicate program over one variable. The
/// empty program every constructor starts from is [`Self::default`], the
/// one spelling of the zeroed program.
#[derive(Clone, Debug, Default)]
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
    consts: Vec<Option<Value>>,
    stack: Vec<Value>,
    prop_buffers: Vec<Vec<Option<Value>>>,
}

enum Operand<'e> {
    Prop(NamedToken),
    Bound(&'e Expr),
}

/// One comparison operand: the node's own property, or a bound the scope
/// admits ([`ValueScope::admits_bound`] — invariant, and not a VALUE
/// binding of the node's own variable).
fn operand<'e>(var: &SmallName, expr: &'e Expr, scope: ValueScope<'_>) -> Option<Operand<'e>> {
    if let Some((v, key)) = var_prop_named(expr) {
        if v == var {
            Some(Operand::Prop(key))
        } else {
            None
        }
    } else if scope.admits_bound(expr, var) {
        Some(Operand::Bound(expr))
    } else {
        None
    }
}

/// The case-mapping call split once: its direction (the type's own name
/// lookup) and its one argument. `None` is any other expression.
fn case_fold_call(expr: &Expr) -> Option<(crate::eval::string::CaseFold, &Expr)> {
    let Expr::Function { name, args, .. } = expr else {
        return None;
    };
    let fold = crate::eval::string::CaseFold::from_function_name(name)?;
    let [inner] = args.as_slice() else {
        return None;
    };
    Some((fold, inner))
}

/// The once-evaluated stage parts [`PreparedBytecode`] is assembled
/// from, as one named record: the lazily-filled row-invariant constants,
/// the reused evaluation stack, and the per-key scratch buffers.
struct PreparedParts {
    consts: Vec<Option<Value>>,
    stack: Vec<Value>,
    prop_buffers: Vec<Vec<Option<Value>>>,
}

/// The value of row-invariant bound `idx`, evaluated on the first read and
/// cached for the rest of the stage. A raising bound surfaces here, at the
/// `LoadConst` a row reaches, not when the stage is prepared.
fn load_const<'c>(
    ctx: ExecCtx<'_>,
    exprs: &[Expr],
    cache: &'c mut [Option<Value>],
    idx: u16,
) -> Result<&'c Value> {
    let slot = &mut cache[usize::from(idx)];
    if slot.is_none() {
        *slot = Some(eval(
            ctx.graph,
            ctx.scope_seed(),
            &exprs[usize::from(idx)],
            ctx.params,
        )?);
    }
    Ok(slot.as_ref().expect("the slot was filled just above"))
}

impl NodeBytecode {
    /// Compile a list of `(key, value)` property-map equality entries plus
    /// optional additional conjuncts (all over `var`) into one
    /// [`NodeBytecode`], against the VALUE `scope` the clause runs under.
    ///
    /// `var` may be `None` when the node pattern is anonymous and only
    /// property-map entries are present; if any `conjuncts` are supplied
    /// without a variable name, compilation declines (`None`).
    pub(crate) fn compile_entries_and_exprs_in_scope<'a>(
        var: Option<&SmallName>,
        entries: impl IntoIterator<Item = (NamedToken, &'a Expr)>,
        conjuncts: impl IntoIterator<Item = &'a Expr>,
        scope: ValueScope<'_>,
    ) -> Option<Self> {
        let mut code = Self::default();
        for (key, value) in entries {
            // The entry protocol's one admission: a map entry's bound has
            // no conjunct variable of its own, so scope-invariance is the
            // whole proof — stated here, at the protocol's entry, never
            // re-proven deeper in the compiler.
            if !scope.bound_invariant(value) {
                return None;
            }
            code.emit_conjunct(|c| c.emit_prop_cmp(key, BinaryOp::Eq, value))?;
        }
        for expr in conjuncts {
            let var = var?;
            code.emit_conjunct(|c| c.emit_bool(var, expr, 0, scope))?;
        }
        (!code.ops.is_empty()).then_some(code)
    }

    /// Compile a single comparison predicate into bytecode. The bound
    /// arrives admission-proven — the kernel's entry collection
    /// (`exec/kernels/program.rs`) proves
    /// [`ValueScope::bound_invariant`] once beside the `Prog::Cmp` form
    /// it compiles to the same bound.
    pub(crate) fn from_cmp(key: NamedToken, op: BinaryOp, bound: &Expr) -> Option<Self> {
        let mut code = Self::default();
        code.emit_prop_cmp(key, op, bound)?;
        Some(code)
    }

    /// Compile a single null-check predicate into bytecode.
    pub(crate) fn from_null(key: NamedToken, is_null: bool) -> Option<Self> {
        let mut code = Self::default();
        let k = code.intern_key(key)?;
        code.push_op(Op::LoadProp(k))?;
        code.push_op(Op::Unary(if is_null {
            UnaryOp::IsNull
        } else {
            UnaryOp::IsNotNull
        }))?;
        Some(code)
    }

    fn prepare_parts(&self) -> PreparedParts {
        let consts = vec![None; self.consts.len()];
        let mut prop_buffers = Vec::with_capacity(self.keys.len());
        for _ in 0..self.keys.len() {
            prop_buffers.push(Vec::new());
        }
        PreparedParts {
            consts,
            stack: Vec::with_capacity(8),
            prop_buffers,
        }
    }

    /// Prepare stage state; each row-invariant bound is evaluated once, on
    /// first use, not here.
    pub(crate) fn prepare(&self, _ctx: ExecCtx<'_>) -> Result<PreparedBytecode<'_>> {
        Ok(Self::assemble(self.prepare_parts(), Cow::Borrowed(self)))
    }

    /// Prepare a stage-owned [`PreparedBytecode`] directly from an owned [`NodeBytecode`].
    pub(crate) fn prepare_owned(self, _ctx: ExecCtx<'_>) -> Result<PreparedBytecode<'static>> {
        Ok(Self::assemble(self.prepare_parts(), Cow::Owned(self)))
    }

    /// The one assembly of a prepared stage: the parts a stage's
    /// predicates prepare once ([`Self::prepare_parts`]) around the code
    /// they belong to, so the `PreparedParts` destructure and the
    /// `PreparedBytecode` field set are stated once.
    fn assemble(parts: PreparedParts, code: Cow<'_, NodeBytecode>) -> PreparedBytecode<'_> {
        let PreparedParts {
            consts,
            stack,
            prop_buffers,
        } = parts;
        PreparedBytecode {
            code,
            consts,
            stack,
            prop_buffers,
        }
    }

    fn push_op(&mut self, op: Op) -> Option<()> {
        if self.ops.len() >= MAX_BYTECODE_OPS {
            return None;
        }
        self.ops.push(op);
        Some(())
    }

    /// Emit one conjunct of a flattened `AND` chain: the first stands alone,
    /// each later one is guarded like the right operand of an explicit
    /// `AND` (ADR-0761), so the guarantee does not depend on whether the
    /// query spelled the conjuncts as one expression or as separate terms.
    fn emit_conjunct(&mut self, conjunct: impl FnOnce(&mut Self) -> Option<()>) -> Option<()> {
        if self.ops.is_empty() {
            conjunct(self)
        } else {
            self.emit_short_circuit(BinaryOp::And, conjunct)
        }
    }

    /// With the left operand on the stack, emit `right` and the combining
    /// `AND`/`OR`, behind a `JumpIfDecided` that skips both once the left
    /// decides; the jump is patched to land just past the combining `Binary`.
    fn emit_short_circuit(
        &mut self,
        op: BinaryOp,
        right: impl FnOnce(&mut Self) -> Option<()>,
    ) -> Option<()> {
        let decisive = op.decisive_value()?;
        let at = self.ops.len();
        self.push_op(Op::JumpIfDecided {
            decisive,
            target: 0,
        })?;
        right(self)?;
        self.push_op(Op::Binary(op))?;
        let target = u16::try_from(self.ops.len()).ok()?;
        self.ops[at] = Op::JumpIfDecided { decisive, target };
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

    /// The `fold(var.key) = fold(<bound>)` shape (REL8-2218), either
    /// operand order — both sides carry the same case-mapping call, the
    /// only form the fused op answers exactly. `None` is not-the-shape:
    /// nothing emitted, the caller falls through to the generic
    /// comparison arms.
    fn try_emit_case_fold_eq(
        &mut self,
        var: &SmallName,
        prop_side: &Expr,
        bound_side: &Expr,
        depth: usize,
        scope: ValueScope<'_>,
    ) -> Option<()> {
        if depth >= MAX_BYTECODE_DEPTH {
            return None;
        }
        // Each side split once into (fold, inner), then the canonical
        // (this node's property | admitted bound) partition.
        let (fold_a, inner_a) = case_fold_call(prop_side)?;
        let (fold_b, inner_b) = case_fold_call(bound_side)?;
        if fold_a != fold_b {
            return None;
        }
        let (Operand::Prop(key), Operand::Bound(bound)) =
            (operand(var, inner_a, scope)?, operand(var, inner_b, scope)?)
        else {
            return None;
        };
        let k = self.intern_key(key)?;
        let c = self.push_const(bound.clone())?;
        self.push_op(Op::CaseFoldEq {
            key: k,
            bound: c,
            fold: fold_a,
        })?;
        Some(())
    }

    /// Emit one property-vs-bound comparison. The bound arrives
    /// admission-proven by each protocol at its entry — the entry
    /// collection ([`Self::compile_entries_and_exprs_in_scope`]) and
    /// [`Self::from_cmp`] prove
    /// [`ValueScope::bound_invariant`] once, the comparison arms of
    /// [`Self::emit_bool`] through [`operand`]'s
    /// [`ValueScope::admits_bound`] — so the shared emitter states the
    /// proof's contract and never re-runs it.
    fn emit_prop_cmp(&mut self, key: NamedToken, op: BinaryOp, bound: &Expr) -> Option<()> {
        let k = self.intern_key(key)?;
        let c = self.push_const(bound.clone())?;
        self.push_op(Op::LoadProp(k))?;
        self.push_op(Op::LoadConst(c))?;
        self.push_op(Op::Binary(op))
    }

    fn emit_bool(
        &mut self,
        var: &SmallName,
        expr: &Expr,
        depth: usize,
        scope: ValueScope<'_>,
    ) -> Option<()> {
        if depth >= MAX_BYTECODE_DEPTH {
            return None;
        }
        match expr {
            Expr::Binary {
                op: op @ (BinaryOp::And | BinaryOp::Or),
                left,
                right,
            } => {
                self.emit_bool(var, left, depth + 1, scope)?;
                self.emit_short_circuit(*op, |c| c.emit_bool(var, right, depth + 1, scope))
            }
            Expr::Unary {
                op: UnaryOp::Not,
                expr: inner,
            } => {
                self.emit_bool(var, inner, depth + 1, scope)?;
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
                if *op == BinaryOp::Eq {
                    if self
                        .try_emit_case_fold_eq(var, left, right, depth, scope)
                        .is_some()
                    {
                        return Some(());
                    }
                    if self
                        .try_emit_case_fold_eq(var, right, left, depth, scope)
                        .is_some()
                    {
                        return Some(());
                    }
                }
                match (operand(var, left, scope)?, operand(var, right, scope)?) {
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
    fn eval_program(
        ctx: ExecCtx<'_>,
        code: &NodeBytecode,
        consts: &mut [Option<Value>],
        stack: &mut Vec<Value>,
        cancel: Option<&CancelToken>,
        mut load_prop: impl FnMut(u16) -> Value,
    ) -> Result<bool> {
        stack.clear();
        let mut pc = 0;
        while let Some(&op) = code.ops.get(pc) {
            pc += 1;
            match op {
                Op::LoadProp(idx) => {
                    stack.push(load_prop(idx));
                }
                Op::LoadConst(idx) => {
                    stack.push(load_const(ctx, &code.consts, consts, idx)?.clone());
                }
                Op::CaseFoldEq { key, bound, fold } => {
                    let v = load_prop(key);
                    let b = load_const(ctx, &code.consts, consts, bound)?.clone();
                    stack.push(crate::eval::string::case_fold_eq(ctx.graph, fold, &v, &b)?);
                }
                Op::Binary(bin_op) => {
                    let rhs = stack.pop().expect("bytecode stack underflow (rhs)");
                    let lhs = stack.pop().expect("bytecode stack underflow (lhs)");
                    stack.push(binary_pure(cancel, bin_op, lhs, rhs)?);
                }
                Op::Unary(un_op) => {
                    let v = stack.pop().expect("bytecode stack underflow (unary)");
                    stack.push(unary(un_op, v)?);
                }
                Op::JumpIfDecided { decisive, target } => {
                    let left = stack.last_mut().expect("bytecode stack underflow (jump)");
                    if left_decides(decisive, left)? {
                        *left = Value::Bool(decisive);
                        pc = usize::from(target);
                    }
                }
            }
        }
        let top = stack
            .pop()
            .expect("compiled bytecode program must leave a result on the stack");
        predicate_value_holds(&top)
    }

    /// Evaluate the compiled predicate against `node`, returning `true` iff
    /// the three-valued result holds under [`predicate_value_holds`].
    pub(crate) fn admits(&mut self, ctx: ExecCtx<'_>, node: NodeId) -> Result<bool> {
        let keys = &self.code.keys;
        let cancel = ctx.graph.cancel_token();
        Self::eval_program(
            ctx,
            &self.code,
            &mut self.consts,
            &mut self.stack,
            cancel,
            |idx| {
                let key = &keys[idx as usize];
                ctx.graph
                    .node_prop_resolved(node, key)
                    .unwrap_or(Value::Null)
            },
        )
    }

    /// Evaluate the compiled predicate across candidate `ids` using `mask` to track active rows.
    ///
    /// Bit `i` in `mask` corresponds to `ids[i]`. Only rows with their bit set are evaluated.
    /// Any row that does not satisfy the predicate (or evaluates to null/false under Cypher 3VL)
    /// has its bit cleared in `mask`.
    ///
    /// If eligible, simple single-property comparisons are fast-pathed via
    /// `ctx.graph.node_filter_range` (`PropStore::filter_range`). Otherwise, referenced properties
    /// are fetched in batch via `ctx.graph.node_prop_batch` into reusable scratch buffers, and the
    /// bytecode is evaluated over surviving candidates.
    pub(crate) fn eval_batch(
        &mut self,
        ctx: ExecCtx<'_>,
        ids: &[NodeId],
        mask: &mut SelectionMask,
    ) -> Result<()> {
        let active = mask.count_ones(ids.len());
        if active == 0 || ids.is_empty() {
            return Ok(());
        }

        // Fast path: single-property comparison via filter_range
        if let [Op::LoadProp(k), Op::LoadConst(c), Op::Binary(bin_op)] = self.code.ops.as_slice() {
            if is_pred_op(*bin_op) {
                let key = &self.code.keys[*k as usize];
                let lit = load_const(ctx, &self.code.consts, &mut self.consts, *c)?;
                if ctx
                    .graph
                    .node_filter_range(ids, key, *bin_op, lit, mask.as_mut_slice())
                    .is_some()
                {
                    return Ok(());
                }
            }
        }

        // Batch load referenced properties
        for (k_idx, key) in self.code.keys.iter().enumerate() {
            let buf = &mut self.prop_buffers[k_idx];
            buf.resize(ids.len(), None);
            ctx.graph.node_prop_batch(ids, key, buf);
        }

        // Evaluate bytecode program per candidate row
        let cancel = ctx.graph.cancel_token();
        let snapshot = *mask;
        for idx in snapshot.iter_set(ids.len()) {
            let passed = Self::eval_program(
                ctx,
                &self.code,
                &mut self.consts,
                &mut self.stack,
                cancel,
                |k_idx| {
                    self.prop_buffers[k_idx as usize][idx]
                        .clone()
                        .unwrap_or(Value::Null)
                },
            )?;
            if !passed {
                mask.clear(idx);
            }
        }
        Ok(())
    }
}

pub(crate) use crate::consumer::BATCH_ROWS;

/// Number of 64-bit words required to represent [`BATCH_ROWS`].
pub(crate) const MASK_WORDS: usize = BATCH_ROWS / 64;

/// Fixed-capacity selection bitmask for up to [`BATCH_ROWS`] rows.
///
/// Backed by a fixed stack array of `[u64; MASK_WORDS]`, paying zero heap allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelectionMask {
    words: [u64; MASK_WORDS],
}

impl SelectionMask {
    /// Create a mask with all bits set up to `len` (where `len <= BATCH_ROWS`).
    /// Bits at indices `>= len` are 0.
    #[allow(dead_code)]
    pub(crate) fn all_set(len: usize) -> Self {
        assert!(
            len <= BATCH_ROWS,
            "len ({len}) exceeds BATCH_ROWS ({BATCH_ROWS})"
        );
        let mut words = [0u64; MASK_WORDS];
        let full_words = len / 64;
        for item in words.iter_mut().take(full_words) {
            *item = u64::MAX;
        }
        let rem = len % 64;
        if rem > 0 {
            words[full_words] = (1u64 << rem) - 1;
        }
        Self { words }
    }

    /// Create an empty mask with no bits set.
    pub(crate) fn empty() -> Self {
        Self {
            words: [0u64; MASK_WORDS],
        }
    }

    /// Whether bit `i` is set.
    #[inline]
    pub(crate) fn is_set(&self, i: usize) -> bool {
        assert!(
            i < BATCH_ROWS,
            "index {i} exceeds BATCH_ROWS ({BATCH_ROWS})"
        );
        (self.words[i / 64] & (1u64 << (i % 64))) != 0
    }

    /// Set bit `i`.
    #[inline]
    pub(crate) fn set(&mut self, i: usize) {
        assert!(
            i < BATCH_ROWS,
            "index {i} exceeds BATCH_ROWS ({BATCH_ROWS})"
        );
        self.words[i / 64] |= 1u64 << (i % 64);
    }

    /// Clear bit `i`.
    #[inline]
    pub(crate) fn clear(&mut self, i: usize) {
        assert!(
            i < BATCH_ROWS,
            "index {i} exceeds BATCH_ROWS ({BATCH_ROWS})"
        );
        self.words[i / 64] &= !(1u64 << (i % 64));
    }

    /// As mutable slice of words for passing to store primitives.
    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u64] {
        &mut self.words
    }

    /// As slice of words.
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn as_slice(&self) -> &[u64] {
        &self.words
    }

    /// Count set bits up to `len`.
    pub(crate) fn count_ones(&self, len: usize) -> usize {
        let bound = len.min(BATCH_ROWS);
        let full_words = bound / 64;
        let mut count = 0usize;
        for item in self.words.iter().take(full_words) {
            count += item.count_ones() as usize;
        }
        let rem = bound % 64;
        if rem > 0 {
            let rem_mask = (1u64 << rem) - 1;
            count += (self.words[full_words] & rem_mask).count_ones() as usize;
        }
        count
    }

    /// Iterate indices of all set bits up to `len`.
    pub(crate) fn iter_set(&self, len: usize) -> SelectionMaskIter {
        let bound = len.min(BATCH_ROWS);
        SelectionMaskIter {
            mask: *self,
            len: bound,
            word_idx: 0,
            current_word: if bound > 0 { self.words[0] } else { 0 },
        }
    }
}

/// Iterator over set bit indices in a [`SelectionMask`].
pub(crate) struct SelectionMaskIter {
    mask: SelectionMask,
    len: usize,
    word_idx: usize,
    current_word: u64,
}

impl Iterator for SelectionMaskIter {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        while self.current_word == 0 {
            self.word_idx += 1;
            if self.word_idx >= MASK_WORDS || self.word_idx * 64 >= self.len {
                return None;
            }
            self.current_word = self.mask.words[self.word_idx];
        }
        let bit = self.current_word.trailing_zeros() as usize;
        let idx = self.word_idx * 64 + bit;
        if idx >= self.len {
            self.current_word = 0;
            return None;
        }
        self.current_word &= self.current_word - 1;
        Some(idx)
    }
}

#[cfg(test)]
mod tests;
