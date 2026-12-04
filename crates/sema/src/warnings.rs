//! Warning-only lexical binding use tracking for Mini-C's existing semantic scopes.
//! A separate stack mirrors Checker::locals, so a name reference marks the
//! nearest binding rather than an unrelated declaration with the same spelling.
//! Tracking is opt-in and never changes the checked representation or codegen.

use super::{Checker, Diagnostic, ReportedDiagnostic, Span, CheckedExpr, CType, Expr, BinOp, const_eval};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(super) struct UsageBinding {
    pub span: Span,
    pub referenced: bool,
    /// Number of ordinary references, excluding the LHS of a plain assignment.
    pub reads: usize,
    /// Number of successful plain assignments to this binding.
    pub writes: usize,
    pub parameter: bool,
    pub exempt: bool,
}

impl Checker {
    /// Only evaluate constants for requested runtime operator warnings.
    pub(super) fn operator_warnings_enabled(&self) -> bool {
        !self.suppress_operator_warnings && (self.warning_policy.enabled("div-by-zero")
            || self.warning_policy.enabled("shift-count-negative")
            || self.warning_policy.enabled("shift-count-overflow")
            || self.warning_policy.enabled("overflow"))
    }

    /// Type-check an operand even when its runtime operation cannot execute.
    /// Restore warning state on both semantic success and failure.
    pub(super) fn check_operator_warning_operand(&mut self, expr: &Expr, span: Span, unevaluated: bool)
        -> Result<CheckedExpr, Diagnostic>
    {
        let saved = self.suppress_operator_warnings;
        self.suppress_operator_warnings |= unevaluated;
        let result = self.check_expr(expr, span);
        self.suppress_operator_warnings = saved;
        result
    }

    /// Diagnose provably invalid integer shift counts and zero divisors. The
    /// computation type is the promoted left operand for shifts, or the usual
    /// arithmetic type for division/remainder. Unknown values are not warned.
    pub(super) fn warn_constant_operator(&mut self, op: BinOp, ty: &CType, rhs: &CheckedExpr, span: Span) {
        if self.suppress_operator_warnings { return; }
        let shift = matches!(op, BinOp::Shl | BinOp::Shr);
        if shift {
            if !self.warning_policy.enabled("shift-count-negative")
                && !self.warning_policy.enabled("shift-count-overflow") { return; }
        } else if !matches!(op, BinOp::Div | BinOp::Mod) || !self.warning_policy.enabled("div-by-zero") {
            return;
        }
        let CType::Integer { rank, .. } = ty.unqualified() else { return; };
        let Ok(mut value) = const_eval::evaluate(rhs, self.target) else { return; };
        // Literal payloads use signed storage even for full-width unsigned
        // constants. Interpret the count in its own target integer type.
        if let CType::Integer { rank, unsigned: true } = rhs.ty.unqualified() {
            value = value.rem_euclid(1i128 << self.target.bits(*rank));
        }
        let width = self.target.bits(*rank);
        let (group, message) = if shift && value < 0 {
            ("shift-count-negative", "shift count is negative".to_owned())
        } else if shift && value >= i128::from(width) {
            ("shift-count-overflow", format!("shift count {value} >= width {width} of promoted left operand"))
        } else if !shift && value == 0 {
            ("div-by-zero", if op == BinOp::Mod { "remainder by zero" } else { "division by zero" }.to_owned())
        } else { return; };
        if self.warning_policy.enabled(group) {
            self.emitted_warnings.push(ReportedDiagnostic::warning(Diagnostic::semantic(span, message), group));
        }
    }

    /// Warn for a signed arithmetic operation with two directly known integer
    /// operands. Deliberately avoid repeated evaluation of nested binary trees:
    /// more general constant propagation belongs in the shared evaluator/SSA
    /// analysis, not a second recursive walk for every arithmetic node.
    pub(super) fn warn_signed_overflow(&mut self, op: BinOp, ty: &CType, lhs: &CheckedExpr,
        rhs: &CheckedExpr, span: Span)
    {
        if self.suppress_operator_warnings || !self.warning_policy.enabled("overflow")
            || !matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod) {
            return;
        }
        let CType::Integer { rank, unsigned: false } = ty.unqualified() else { return; };
        let bound = 1i128 << (self.target.bits(*rank) - 1);
        let Some(a) = self.warning_integer_literal(lhs, ty) else { return; };
        let Some(b) = self.warning_integer_literal(rhs, ty) else { return; };
        // Signed quotient overflow also makes remainder undefined.
        let overflow = match op {
            BinOp::Add => !(-bound..bound).contains(&(a + b)),
            BinOp::Sub => !(-bound..bound).contains(&(a - b)),
            BinOp::Mul => !(-bound..bound).contains(&(a * b)),
            BinOp::Div | BinOp::Mod => a == -bound && b == -1,
            _ => return,
        };
        if overflow { self.emit_signed_overflow(span); }
    }

    /// Recognize signed-minimum negation after the integer promotion.
    pub(super) fn warn_signed_negation(&mut self, ty: &CType, operand: &CheckedExpr, span: Span) {
        if self.suppress_operator_warnings || !self.warning_policy.enabled("overflow") { return; }
        let CType::Integer { rank, unsigned: false } = ty.unqualified() else { return; };
        let min = -(1i128 << (self.target.bits(*rank) - 1));
        if self.warning_integer_literal(operand, ty) == Some(min) {
            self.emit_signed_overflow(span);
        }
    }

    /// Constant leaf or a single literal negation/cast. This local check
    /// does not recursively analyze arithmetic subexpressions. Normalize the
    /// payload to the operand's type and then the computation type, respecting
    /// unsigned literals stored in signed payloads and target truncation.
    fn warning_integer_literal(&self, expr: &CheckedExpr, ty: &CType) -> Option<i128> {
        use crate::CheckedExprKind::{Convert, EnumConstant, Literal, Unary};
        use mini_c_syntax::ast::UnOp;
        let normalize = |value: i128, ty: &CType| {
            let CType::Integer { rank, unsigned } = ty.unqualified() else { return None; };
            if *rank == crate::IntRank::Bool { return Some(i128::from(value != 0)); }
            let modulus = 1i128 << self.target.bits(*rank);
            let value = value.rem_euclid(modulus);
            Some(if *unsigned || value < modulus / 2 { value } else { value - modulus })
        };
        let leaf = |e: &CheckedExpr| {
            if !matches!(e.kind, Literal(_) | EnumConstant(_)) { return None; }
            normalize(const_eval::evaluate(e, self.target).ok()?, &e.ty)
        };
        let value = match &expr.kind {
            Literal(_) | EnumConstant(_) => leaf(expr)?,
            Convert(inner) => normalize(leaf(inner)?, &expr.ty)?,
            Unary(UnOp::Neg | UnOp::Plus, inner) => {
                // The existing evaluator checks signed negation overflow.
                leaf(inner)?;
                normalize(const_eval::evaluate(expr, self.target).ok()?, &expr.ty)?
            }
            _ => return None,
        };
        normalize(value, ty)
    }

    /// Report the result without altering checked expression semantics.
    fn emit_signed_overflow(&mut self, span: Span) {
        self.emitted_warnings.push(ReportedDiagnostic::warning(
            Diagnostic::semantic(span, "signed integer overflow in constant arithmetic"), "overflow"));
    }

    /// Optional style diagnostic for exact floating-point equality/inequality.
    pub(super) fn warn_float_equality(&mut self, op: BinOp, common: &CType, span: Span) {
        if matches!(op, BinOp::Eq | BinOp::Ne) && matches!(common.unqualified(), CType::Floating(_))
            && self.warning_policy.enabled("float-equal")
        {
            self.emitted_warnings.push(ReportedDiagnostic::warning(
                Diagnostic::semantic(span, "exact floating-point equality comparison"), "float-equal"));
        }
    }

    /// Add a use-tracking scope matching the semantic identifier scope.
    pub(super) fn push_warning_scope(&self) {
        if self.track_unused_warnings() {
            self.warning_scopes.borrow_mut().push(HashMap::new());
        }
    }

    /// Whether either currently implemented unused-name analysis is requested.
    fn track_unused_warnings(&self) -> bool {
        self.warning_policy.enabled("unused-variable")
            || self.warning_policy.enabled("unused-parameter")
            || self.warning_policy.enabled("unused-but-set-variable")
    }

    /// Register only addressable ordinary declarations, not typedefs or extern aliases.
    pub(super) fn register_warning_binding(&self, name: &str, span: Span, parameter: bool, exempt: bool) {
        if !self.track_unused_warnings() || name.is_empty() { return; }
        if let Some(scope) = self.warning_scopes.borrow_mut().last_mut() {
            scope.insert(name.to_owned(), UsageBinding { span, referenced: false, reads: 0, writes: 0, parameter, exempt });
        }
    }

    /// Mark the innermost visible binding, including inside nested expressions.
    pub(super) fn reference_warning_binding(&self, name: &str) {
        if !self.track_unused_warnings() { return; }
        for scope in self.warning_scopes.borrow_mut().iter_mut().rev() {
            if let Some(binding) = scope.get_mut(name) {
                binding.referenced = true;
                binding.reads += 1;
                break;
            }
        }
    }

    /// Reclassify the checked name reference on a plain assignment's LHS
    /// as a write. The expression checker has already visited the LHS once.
    pub(super) fn write_warning_binding(&self, name: &str) {
        if !self.track_unused_warnings() { return; }
        for scope in self.warning_scopes.borrow_mut().iter_mut().rev() {
            if let Some(binding) = scope.get_mut(name) {
                binding.reads = binding.reads.saturating_sub(1);
                binding.writes += 1;
                break;
            }
        }
    }

    /// Retire scope-local use records and emit diagnostics for never-referenced bindings.
    pub(super) fn pop_warning_scope(&mut self) {
        if !self.track_unused_warnings() { return; }
        let Some(scope) = self.warning_scopes.get_mut().pop() else { return; };
        let mut bindings: Vec<_> = scope.into_iter().collect();
        bindings.sort_by(|(name_a, a), (name_b, b)| {
            a.span.lo.cmp(&b.span.lo).then_with(|| name_a.cmp(name_b))
        });
        for (name, binding) in bindings {
            if binding.exempt { continue; }
            let (group, message) = if !binding.referenced {
                if binding.parameter {
                    ("unused-parameter", format!("unused parameter '{name}'"))
                } else {
                    ("unused-variable", format!("unused variable '{name}'"))
                }
            } else if !binding.parameter && binding.writes > 0 && binding.reads == 0 {
                ("unused-but-set-variable", format!("variable '{name}' set but not used"))
            } else {
                continue;
            };
            if !self.warning_policy.enabled(group) { continue; }
            self.emitted_warnings.push(ReportedDiagnostic::warning(
                Diagnostic::semantic(binding.span, message), group,
            ));
        }
    }
}

#[cfg(test)]
#[path = "warnings_tests.rs"]
mod tests;
