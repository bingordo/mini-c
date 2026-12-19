//! Warning-only lexical binding use tracking for Mini-C's existing semantic scopes.
//! A separate stack mirrors Checker::locals, so a name reference marks the
//! nearest binding rather than an unrelated declaration with the same spelling.
//! Tracking is opt-in and never changes the checked representation or codegen.

use super::{Checker, Diagnostic, ReportedDiagnostic, Span, CheckedExpr, CType, Expr, BinOp, UnOp, CheckedExprKind, const_eval};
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

    /// Warn only for signed arithmetic whose operands are individually constant.
    /// An invalid inner expression is diagnosed at its own operator, not again here.
    pub(super) fn warn_signed_overflow(&mut self, expr: &CheckedExpr, span: Span) {
        if self.suppress_operator_warnings || !self.warning_policy.enabled("overflow") {
            return;
        }
        let CType::Integer { rank, unsigned: false } = expr.ty.unqualified() else { return; };
        let bits = self.target.bits(*rank);
        let bound = 1i128 << (bits - 1);
        let constant = |operand: &CheckedExpr| {
            const_eval::evaluate(operand, self.target).ok()
                .filter(|value| (-bound..bound).contains(value))
        };
        let result = match &expr.kind {
            CheckedExprKind::Unary(UnOp::Neg, operand) => {
                let Some(value) = constant(operand) else { return; };
                value.checked_neg()
            }
            CheckedExprKind::Binary(op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod), lhs, rhs) => {
                let Some(b) = constant(rhs) else { return; };
                let Some(a) = constant(lhs) else { return; };
                match op {
                    BinOp::Add => a.checked_add(b),
                    BinOp::Sub => a.checked_sub(b),
                    BinOp::Mul => a.checked_mul(b),
                    // Both division and remainder are undefined when the
                    // mathematical quotient cannot fit the promoted type.
                    BinOp::Div | BinOp::Mod if a == -bound && b == -1 => Some(bound),
                    BinOp::Div | BinOp::Mod => return,
                    _ => unreachable!(),
                }
            }
            _ => return,
        };
        if result.is_none_or(|value| !(-bound..bound).contains(&value)) {
            self.emitted_warnings.push(ReportedDiagnostic::warning(
                Diagnostic::semantic(span, format!("signed integer overflow in {bits}-bit expression")), "overflow",
            ));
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
