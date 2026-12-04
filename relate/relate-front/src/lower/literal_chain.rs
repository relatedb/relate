//! The number-literal chain regroup (ADR-0779): a product whose operands
//! include number constants lowers in the reference engine's regrouped
//! form, the literals multiplied together first and the non-literal
//! operand multiplied by that product last — so `x * 1.0E308 * 10`
//! evaluates as `x * (1.0E308 * 10)`, the shape the reference planner's
//! constant folding hands its runtime.
//!
//! The rewrite is structural: it reorders the product and never folds a
//! value at lowering. A literal-only subtree evaluates to exactly the
//! value the reference folds it to (the same checked integer and IEEE
//! float arithmetic), and a subtree whose fold the reference declines
//! (integer overflow, integer division by zero) fails the same way when
//! the regrouped product evaluates it. Being value-free, the rewrite reads
//! an `INT`/`FLOAT` auto-parameter (ADR-0503) as the literal it was
//! extracted from, so a cached template's parameterized compile regroups
//! exactly as the literal statement does.

use super::expr::{bin_op, unary_op};
use super::*;

use relate_core::{binary_operator_kind, LiteralValueKind};
use relate_parser::NumberKind;

/// One product, its multiplications made explicit: the regroup reorders
/// the spine, the leaves are the parser's own subtrees, borrowed — never
/// cloned — and lowered as written.
enum Spine<'a> {
    Leaf {
        expr: &'a cl::Expr,
        constant: Option<LiteralValueKind>,
    },
    Product {
        left: Box<Spine<'a>>,
        right: Box<Spine<'a>>,
        constant: Option<LiteralValueKind>,
    },
}

impl<'a> Spine<'a> {
    /// The number constant this operand is to the reference's folding —
    /// `None` when it is not one.
    fn constant(&self) -> Option<LiteralValueKind> {
        match self {
            Spine::Leaf { constant, .. } | Spine::Product { constant, .. } => *constant,
        }
    }

    fn product(left: Spine<'a>, right: Spine<'a>) -> Spine<'a> {
        let constant = left
            .constant()
            .zip(right.constant())
            .and_then(|(l, r)| binary_operator_kind(mdb::BinaryOp::Mul.as_str(), Some(l), Some(r)));
        Spine::Product {
            left: Box::new(left),
            right: Box::new(right),
            constant,
        }
    }

    /// A product with a constant operand, split into that constant and
    /// the other operand — the right operand checked first, the
    /// reference's rule order — or the spine itself back when it is no
    /// such product.
    fn split_constant(self) -> std::result::Result<(Spine<'a>, Spine<'a>), Spine<'a>> {
        match self {
            Spine::Product { left, right, .. } if right.constant().is_some() => Ok((*right, *left)),
            Spine::Product { left, right, .. } if left.constant().is_some() => Ok((*left, *right)),
            other => Err(other),
        }
    }

    fn lower(self) -> Result<mdb::Expr> {
        match self {
            Spine::Leaf { expr, .. } => lower_expr(expr),
            Spine::Product { left, right, .. } => Ok(mdb::Expr::Binary {
                op: mdb::BinaryOp::Mul,
                left: Box::new(left.lower()?),
                right: Box::new(right.lower()?),
            }),
        }
    }
}

/// Lower the product `left * right` in its regrouped form.
pub(super) fn lower_product(left: &cl::Expr, right: &cl::Expr) -> Result<mdb::Expr> {
    regroup(spine(left), spine(right)).lower()
}

/// The spine of one product operand, bottom-up: a nested product (read
/// through parentheses — the reference's tree carries none) regroups
/// before its parent looks at it.
fn spine(expr: &cl::Expr) -> Spine<'_> {
    let expr = unparen(expr);
    match expr {
        cl::Expr::Binary(b) if matches!(bin_op(b.op), Ok(mdb::BinaryOp::Mul)) => {
            regroup(spine(&b.left), spine(&b.right))
        }
        _ => Spine::Leaf {
            expr,
            constant: number_constant(expr),
        },
    }
}

/// The reference's product rules, in its order: a product of two
/// constants is a constant (folded); a constant left operand moves right;
/// a constant right operand of a product whose own operand is a constant
/// multiplies with that constant first, the product's other operand
/// moving out — and the result regroups again, so a longer chain
/// collapses to one constant product on the right.
fn regroup<'a>(left: Spine<'a>, right: Spine<'a>) -> Spine<'a> {
    match (left.constant(), right.constant()) {
        (Some(_), Some(_)) | (None, None) => Spine::product(left, right),
        (Some(_), None) => regroup(right, left),
        (None, Some(_)) => match left.split_constant() {
            Ok((constant, other)) => regroup(regroup(constant, right), other),
            Err(left) => Spine::product(left, right),
        },
    }
}

/// Whether `expr` is a number constant to the reference's folding, and of
/// which kind: a number literal — `Infinity` and `NaN` are not — or an
/// auto-parameter extracted from one; a negative literal (the minus
/// written directly on the number); a unary plus over a constant; the
/// negation of an integer constant; and an arithmetic operator over two
/// constants. The negation of a parenthesized float constant is not one:
/// the reference rewrites it to a subtraction from zero that its folding
/// pass leaves unfolded.
fn number_constant(expr: &cl::Expr) -> Option<LiteralValueKind> {
    match unparen(expr) {
        cl::Expr::Unary(u) => match unary_op(u.op).ok()? {
            mdb::UnaryOp::Minus => signed_number(&u.expr).or_else(|| {
                number_constant(&u.expr).filter(|kind| *kind == LiteralValueKind::Integer)
            }),
            mdb::UnaryOp::Plus => number_constant(&u.expr),
            mdb::UnaryOp::Not | mdb::UnaryOp::IsNull | mdb::UnaryOp::IsNotNull => None,
        },
        // The engine's one operator-kind table decides the folded
        // constant's kind; a non-arithmetic operator over two constants
        // (a connective) is no number.
        cl::Expr::Binary(b) => binary_operator_kind(
            b.op,
            Some(number_constant(&b.left)?),
            Some(number_constant(&b.right)?),
        )
        .filter(|kind| kind.is_numeric()),
        other => signed_number(other),
    }
}

/// A number token as written — a literal or a number auto-parameter —
/// with no parentheses around it: the operand a minus sign makes a
/// negative literal.
fn signed_number(expr: &cl::Expr) -> Option<LiteralValueKind> {
    match expr {
        cl::Expr::Literal(cl::LiteralValue::Integer(_)) => Some(LiteralValueKind::Integer),
        cl::Expr::Literal(cl::LiteralValue::Float(f)) if f.is_finite() => {
            Some(LiteralValueKind::Float)
        }
        cl::Expr::Parameter(name) => {
            relate_parser::auto_parameter_number_kind(name).map(|kind| match kind {
                NumberKind::Integer => LiteralValueKind::Integer,
                NumberKind::Float => LiteralValueKind::Float,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "literal_chain_tests.rs"]
mod tests;
