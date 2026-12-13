//! Lower checked GNU arithmetic into ordinary checked expressions, keeping
//! source argument evaluation single-shot and arithmetic unsigned. The
//! magnitude/sign representation handles mixed signedness without invoking
//! signed overflow or requiring a wider native integer type.
use super::*;

fn literal(ty: &CType, value: u64) -> CheckedExpr {
    CheckedExpr::value(ty.clone(), CheckedExprKind::Literal(value))
}
fn bin(ty: &CType, op: BinOp, a: CheckedExpr, b: CheckedExpr) -> CheckedExpr {
    CheckedExpr::value(ty.clone(), CheckedExprKind::Binary(op, Box::new(a), Box::new(b)))
}
fn cmp(op: BinOp, a: CheckedExpr, b: CheckedExpr) -> CheckedExpr {
    bin(&CType::int(), op, a, b)
}
fn select(ty: &CType, cond: CheckedExpr, yes: CheckedExpr, no: CheckedExpr) -> CheckedExpr {
    CheckedExpr::value(ty.clone(), CheckedExprKind::Conditional(Box::new(cond), Box::new(yes), Box::new(no)))
}
fn not(value: CheckedExpr) -> CheckedExpr {
    cmp(BinOp::Eq, value, literal(&CType::int(), 0))
}

struct Temps {
    statements: Vec<CheckedStmt>,
    id: u64,
    span: Span,
}
impl Temps {
    fn save(&mut self, value: CheckedExpr) -> CheckedExpr {
        let ty = value.ty.clone();
        let name = format!(".Lmini_c_overflow_{}_{}", self.id, self.statements.len());
        self.statements.push(CheckedStmt::Decl(CheckedDecl {
            symbol_attributes: Default::default(),
            storage: StorageClass::Default, runtime_bounds: Box::default(),
            is_inline: false, name: name.clone(), ty: ty.clone(),
            linkage: Linkage::None, asm_label: None, initializer: Some(value), span: self.span,
        }));
        CheckedExpr { ty, category: Category::LValue, kind: CheckedExprKind::Name(name),
            source_span: None }.rvalue()
    }
}

impl Checker {
    pub(super) fn check_overflow_builtin(&mut self, op: BinOp, fixed: Option<(IntRank, bool)>,
        args: &[Expr], span: Span) -> Result<CheckedExpr, Diagnostic> {
        if args.len() != 3 {
            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticWrongArgumentCount,
                "checked arithmetic builtin requires three arguments"));
        }
        if self.result_ty.is_none() || self.capturing_vla_bounds.is_some() {
            return Err(type_error(span, "checked arithmetic builtin requires function scope"));
        }
        let mut a = self.check_expr(&args[0], span)?.rvalue();
        let mut b = self.check_expr(&args[1], span)?.rvalue();
        let out = self.check_expr(&args[2], span)?.rvalue();
        let CType::Pointer(pointee) = &out.ty else {
            return Err(type_error(span, "checked arithmetic requires an integer output pointer"));
        };
        let CType::Integer { rank, unsigned } = pointee.unqualified() else {
            return Err(type_error(span, "checked arithmetic requires an integer output pointer"));
        };
        if *rank == IntRank::Bool || pointee.is_const() || pointee.is_atomic() {
            return Err(type_error(span, "checked arithmetic requires a writable non-atomic non-bool integer output"));
        }
        let dest = pointee.unqualified().clone();
        let place_ty = pointee.as_ref().clone();
        let (dest_bits, dest_unsigned) = (self.target.bits(*rank), *unsigned);
        if !a.ty.is_integer() || !b.ty.is_integer() {
            return Err(type_error(span, "checked arithmetic requires integer operands"));
        }
        if let Some((rank, unsigned)) = fixed {
            let ty = CType::Integer { rank, unsigned };
            if dest != ty {
                return Err(type_error(span, "fixed checked arithmetic builtin output type mismatch"));
            }
            a = self.convert(a, &ty);
            b = self.convert(b, &ty);
        }
        let wide = CType::Integer { rank: IntRank::LongLong, unsigned: true };
        let width = self.target.bits(IntRank::LongLong);
        if width != 64 || dest_bits > width || [&a, &b].iter().any(|e|
            !matches!(e.ty.unqualified(), CType::Integer { rank, .. } if self.target.bits(*rank) <= width)) {
            return Err(type_error(span, "checked arithmetic requires supported integer widths up to 64 bits"));
        }
        let id = self.next_inferred_local_identity;
        self.next_inferred_local_identity = id.checked_add(1)
            .ok_or_else(|| type_error(span, "checked arithmetic temporary identity overflow"))?;
        let mut t = Temps { statements: Vec::new(), id, span };
        // Capture source arguments in source order, before any store to the output.
        let a = t.save(a);
        let b = t.save(b);
        let out = t.save(out);
        let zero = || literal(&wide, 0);
        let sign = |v: &CheckedExpr| {
            if matches!(v.ty.unqualified(), CType::Integer { unsigned: false, .. }) {
                let signed = CType::Integer { rank: IntRank::LongLong, unsigned: false };
                cmp(BinOp::Lt, self.convert(v.clone(), &signed), literal(&signed, 0))
            } else { literal(&CType::int(), 0) }
        };
        let sa = t.save(sign(&a));
        let sb = t.save(sign(&b));
        let magnitude = |v: CheckedExpr, neg: CheckedExpr| {
            let u = self.convert(v, &wide);
            select(&wide, neg, bin(&wide, BinOp::Sub, zero(), u.clone()), u)
        };
        let ma = t.save(magnitude(a, sa.clone()));
        let mb = t.save(magnitude(b, sb.clone()));
        let (neg, magnitude, beyond) = if op == BinOp::Mul {
            let neg = t.save(cmp(BinOp::Ne, sa, sb));
            let mag = t.save(bin(&wide, BinOp::Mul, ma.clone(), mb.clone()));
            // Division is evaluated only when the divisor is nonzero.
            let beyond = t.save(bin(&CType::int(), BinOp::And,
                cmp(BinOp::Ne, mb.clone(), zero()),
                cmp(BinOp::Gt, ma, bin(&wide, BinOp::Div, literal(&wide, u64::MAX), mb))));
            (neg, mag, beyond)
        } else {
            let sb = if op == BinOp::Sub { not(sb) } else { sb };
            let same = t.save(cmp(BinOp::Eq, sa.clone(), sb.clone()));
            let a_ge = t.save(cmp(BinOp::Ge, ma.clone(), mb.clone()));
            let neg = t.save(select(&CType::int(), same.clone(), sa.clone(),
                select(&CType::int(), a_ge.clone(), sa, sb)));
            let mag = t.save(select(&wide, same.clone(),
                bin(&wide, BinOp::Add, ma.clone(), mb.clone()),
                select(&wide, a_ge, bin(&wide, BinOp::Sub, ma.clone(), mb.clone()),
                    bin(&wide, BinOp::Sub, mb, ma.clone()))));
            let beyond = t.save(bin(&CType::int(), BinOp::And, same,
                cmp(BinOp::Lt, mag.clone(), ma)));
            (neg, mag, beyond)
        };
        // The sign of exact zero is immaterial. The low bits are always
        // stored, including when the mathematical result is out of range.
        let range = if dest_unsigned {
            let max = u64::MAX >> (64 - dest_bits);
            bin(&CType::int(), BinOp::Or,
                cmp(BinOp::Gt, magnitude.clone(), literal(&wide, max)),
                bin(&CType::int(), BinOp::And, neg.clone(),
                    cmp(BinOp::Ne, magnitude.clone(), zero())))
        } else {
            let negative_limit = 1u64 << (dest_bits - 1);
            cmp(BinOp::Gt, magnitude.clone(), select(&wide, neg.clone(),
                literal(&wide, negative_limit), literal(&wide, negative_limit - 1)))
        };
        let overflow = t.save(bin(&CType::int(), BinOp::Or, beyond, range));
        let low = select(&wide, neg, bin(&wide, BinOp::Sub, zero(), magnitude.clone()), magnitude);
        let place = CheckedExpr { ty: place_ty, category: Category::LValue,
            kind: CheckedExprKind::Unary(UnOp::Deref, Box::new(out)), source_span: None };
        t.statements.push(CheckedStmt::Expr(Some(CheckedExpr::value(dest.clone(),
            CheckedExprKind::Assign(Box::new(place), Box::new(self.convert(low, &dest)))))));
        let boolean = CType::Integer { rank: IntRank::Bool, unsigned: true };
        Ok(CheckedExpr::value(boolean.clone(), CheckedExprKind::StatementExpression {
            statements: t.statements, result: Some(Box::new(self.convert(overflow, &boolean))),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_covers_generic_and_fixed_operations() {
        for op in ["add", "sub", "mul"] {
            for prefix in ["", "s", "u"] {
                for suffix in if prefix.is_empty() { &[""][..] } else { &["", "l", "ll"][..] } {
                    let name = format!("__builtin_{prefix}{op}{suffix}_overflow");
                    assert!(builtins::overflow_builtin(&name).is_some(), "{name}");
                }
            }
        }
    }

    #[test]
    fn checked_overflow_builtin_preserves_operand_types_and_output_contract() {
        use mini_c_syntax::parser::Parser;
        fn check(src: &str) -> Result<(), Diagnostic> {
            let mut parser = Parser::new(src);
            let mut checker = Checker::new(Target::default())?;
            check_stream(&mut parser, &mut checker, |_| Ok(()))
        }
        for op in ["add", "sub", "mul"] {
            for (a,b,out) in [("int","unsigned long","long"), ("long","long","long"),
                ("unsigned long","long","unsigned long"), ("short","int","short"),
                ("unsigned char","long","unsigned char")] {
                let source = format!("int f({a} a,{b} b,{out} *out){{return __builtin_{op}_overflow(a,b,out);}}");
                check(&source).unwrap_or_else(|e| panic!("{source}: {e:?}"));
            }
        }
        for source in [
            "int f(int a,int b){return __builtin_add_overflow(a,b,0);}",
            "int f(int a,int b,const int *p){return __builtin_mul_overflow(a,b,p);}",
            "int f(int a,int b,_Bool *p){return __builtin_sub_overflow(a,b,p);}",
            "int f(double a,int b,int *p){return __builtin_add_overflow(a,b,p);}",
            "int f(int a,int b,long *p){return __builtin_sadd_overflow(a,b,p);}",
        ] { assert!(check(source).is_err(), "{source}"); }
    }
}
