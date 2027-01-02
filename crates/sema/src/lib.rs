//! Streaming, backend-neutral semantic analysis for the supported C subset.
//! A caller delivers one external item at a time; completed function ASTs are
//! never retained in the checker. No filesystem, global state or output side effects.
pub mod types;
pub mod const_eval;
pub mod float_literal;
pub mod builtins;
mod overflow_builtin;
mod warnings;
mod vm_scope;
#[allow(dead_code)] // generated target ISA tables remain test oracles, not source admission
mod asm_gp_rmw;
#[allow(dead_code)] // source checker does not decode assembler mnemonics
mod asm_gp_mov;
mod asm_names;
pub mod asm_output_roles;
#[cfg(test)]
mod asm_names_tests;
#[cfg(test)]
mod asm_gp_mov_tests;

use std::collections::{BTreeMap, HashMap};
use std::cell::{Cell, RefCell};
use mini_c_syntax::ast::{BinOp, Decl, Designator, Expr, FloatRank, Function, Span, StaticAssert, Stmt, StorageClass, SymbolAttributes, TagKind, Type, UnOp};
use mini_c_syntax::diag::{Diagnostic, DiagnosticCode, ReportedDiagnostic, WarningPolicy};

/// Bound semantic recursion independently of parser nesting. A long
/// left-associative expression is parsed iteratively but checked recursively.
const MAX_RECURSION_DEPTH: usize = 512;
/// Aggregate records at least this large receive a lazily cached member-name
/// index. Smaller records stay on the allocation-free linear scan.
const MEMBER_INDEX_THRESHOLD: usize = 16;
use mini_c_syntax::stream::{ExternalItem, ItemSource};

pub use types::{CType, IntRank, Target};
use types::{type_error, StructMember};
use warnings::UsageBinding;

/// Backend-private, per-function ELF object for C99's implicit
/// `static const char __func__[] = "function-name"`. Source identifiers
/// cannot contain '.', so this name never collides with a C declaration.
pub fn implicit_function_name_symbol(name: &str) -> String {
    format!(".Lmini_c_funcname_{name}")
}

/// Names emitted only by the checker for objects with static storage and
/// no C linkage; the '.' prefix cannot occur in a source identifier.
pub fn is_private_block_static_symbol(name: &str) -> bool {
    name.starts_with(".Lmini_c_block_static_") || name.starts_with(".Lmini_c_funcname_")
}

/// Internal direct-call identity for hosted runtime builtins. It is not a
/// source declaration or a linker symbol; native consumers must import the
/// contract's library symbol with the checked signature.
pub fn runtime_builtin_callee(name: &str) -> Option<builtins::runtime::RuntimeBuiltinSpec> {
    builtins::runtime::lookup_runtime_builtin(name.strip_prefix(".mini_c_runtime.")?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linkage { None, Internal, External }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category { Value, LValue, Function }

#[derive(Debug, Clone, PartialEq)]
pub enum CheckedExprKind {
    Literal(u64),
    /// Exact token retained until target-specific floating rounding is supported.
    FloatLiteral(String),
    EnumConstant(i128),
    /// Narrow C string including its trailing NUL; storage is emitted by the backend.
    StringLiteral(Vec<u8>),
    /// Typed, positional aggregate initializer values, in member order.
    Initializer(Vec<CheckedExpr>),
    /// Source-order explicit member/array-element initializers. Missing
    /// entries are zero-filled by codegen, without materializing huge holes.
    /// A later initializer of the same target displaces its earlier value,
    /// including the earlier expression's effects under the target ABI.
    SparseInitializer(Vec<(usize, CheckedExpr)>),
    /// F3 nested field/array designators. Each complete path contains
    /// checked subobject indices from the outer aggregate to the initialized
    /// object; disjoint paths can share an outer aggregate without erasing
    /// previous writes or re-zeroing the enclosing subobject.
    DeepInitializer(Vec<(Vec<usize>, CheckedExpr)>),
    /// An addressable C99 compound literal with automatic block storage.
    /// Its initializer runs when control evaluates this expression; each
    /// syntactic occurrence owns its own stack storage.
    CompoundLiteral(Box<CheckedExpr>),
    /// File-scope C99 compound literal with static storage duration. The
    /// private symbol uniquely identifies the object across initializers;
    /// unlike an automatic literal, this object must be emitted into ELF
    /// data, not materialized in a stack slot on evaluation.
    StaticCompoundLiteral { symbol: String, initializer: Box<CheckedExpr> },
    Name(String),
    Unary(UnOp, Box<CheckedExpr>),
    Binary(BinOp, Box<CheckedExpr>, Box<CheckedExpr>),
    /// Scoped GNU statement expression. The final expression is evaluated once
    /// before the lexical scope is left; None denotes a void result.
    StatementExpression { statements: Vec<CheckedStmt>, result: Option<Box<CheckedExpr>> },
    /// Sequenced left-to-right comma; result is always a non-lvalue.
    Comma(Box<CheckedExpr>, Box<CheckedExpr>),
    /// Lazy, non-lvalue C conditional; both arms are coerced to one result type.
    Conditional(Box<CheckedExpr>, Box<CheckedExpr>, Box<CheckedExpr>),
    Assign(Box<CheckedExpr>, Box<CheckedExpr>),
    /// The compound operator is applied to the old lvalue and right operand
    /// at computation_ty, then narrowed once to the lvalue type.
    CompoundAssign(BinOp, Box<CheckedExpr>, Box<CheckedExpr>, CType),
    /// Prefix/postfix ++/--, preserving a single lvalue and its computation type.
    Update { target: Box<CheckedExpr>, increment: bool, postfix: bool, computation_ty: CType },
    Call(Box<CheckedExpr>, Vec<CheckedExpr>),
    /// GCC __builtin_ctz(unsigned int): the argument is evaluated exactly once.
    /// As in GCC, a zero operand has undefined behavior; callers must guard it.
    BuiltinCtz(Box<CheckedExpr>),
    /// Count bits of the converted unsigned operand; result is C int.
    BuiltinBitCount(builtins::BitCountKind, Box<CheckedExpr>),
    /// Byte-reverse an exact unsigned width after one source conversion.
    BuiltinByteSwap(u8, Box<CheckedExpr>),
    /// Portable fixed-width bit manipulation. Operands are converted once to
    /// the exact unsigned width before target-neutral TypeId lowering.
    BuiltinBitManip(builtins::BitManipKind, u8, Vec<CheckedExpr>),
    BuiltinIsNan(Box<CheckedExpr>),
    BuiltinIsInfSign(Box<CheckedExpr>),
    /// GNU `__builtin_va_start(list, last)` and C23
    /// `__builtin_c23_va_start(list[, last])`: `list` is an rvalue pointer
    /// to the SysV `__va_list_tag`; the second source argument is not
    /// retained.
    BuiltinVaStart(Box<CheckedExpr>),
    /// GNU `__builtin_va_arg(list, type)`: checked requested type is `ty`.
    BuiltinVaArg { list: Box<CheckedExpr> },
    /// GNU `__builtin_va_end(list)` for an rvalue pointer to `__va_list_tag`.
    BuiltinVaEnd(Box<CheckedExpr>),
    /// GNU `__builtin_va_copy(dest, src)` for two va_list pointers.
    BuiltinVaCopy { dest: Box<CheckedExpr>, src: Box<CheckedExpr> },
    /// GNU `__builtin_unreachable()`: void, noreturn control-flow terminator.
    BuiltinUnreachable,
    /// Typed GNU atomic builtin. Runtime operands are evaluated once; dynamic
    /// memory-order arguments are evaluated and strengthened to seq_cst, and a
    /// dynamic weak flag is evaluated and strengthened to a strong compare.
    /// Native TypeId lowering must be explicit; Cranelift rejects this until
    /// correct machine atomics exist.
    BuiltinAtomic(Box<CheckedAtomicBuiltin>),
    Convert(Box<CheckedExpr>),
    Load(Box<CheckedExpr>),
    /// Array lvalue conversion yields a pointer to the first element,
    /// without loading the entire aggregate into a scalar.
    ArrayDecay(Box<CheckedExpr>),
    /// Addressable member of a structure, with its checked byte offset.
    Member(Box<CheckedExpr>, u64),
    /// A non-addressable C bit-field member, stored in one 32-bit unit.
    /// It retains integer lvalue semantics for assignment and ++/--.
    BitFieldMember(Box<CheckedExpr>, u64, u8, u8),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedAtomicBuiltin {
    pub builtin: builtins::BuiltinId,
    /// Only runtime value operands in original evaluation order. Dynamic
    /// order/weak arguments are evaluated once as pre-operation wrappers and
    /// are not included here.
    pub operands: Vec<CheckedExpr>,
    pub bytes: u8,
    pub alignment: u8,
    /// GNU C11 memory-order constants 0..=5.
    pub success_order: u8,
    pub failure_order: Option<u8>,
    pub weak: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedExpr {
    pub ty: CType,
    pub category: Category,
    pub kind: CheckedExprKind,
    /// Exact parser-owned byte span, only present for Expr::Located. Generated
    /// implicit conversions inherit their operand's location, never guess.
    pub source_span: Option<Span>,
}

impl CheckedExpr {
    fn value(ty: CType, kind: CheckedExprKind) -> Self {
        Self { ty, category: Category::Value, kind, source_span:None }
    }
    fn with_original_span(mut self, source_span:Option<Span>)->Self {
        self.source_span=source_span;
        self
    }
    /// Carry the value-width property through C expressions which still
    /// denote the bit-field's value (including assignment and ++/--), but
    /// not through explicit casts which create an ordinary integer value.
    fn bit_field_width(&self) -> Option<u8> {
        match &self.kind {
            CheckedExprKind::BitFieldMember(_, _, _, width) => Some(*width),
            CheckedExprKind::Load(inner)
            | CheckedExprKind::Assign(inner, _)
            | CheckedExprKind::Comma(_, inner)
            | CheckedExprKind::Update { target: inner, .. }
            | CheckedExprKind::CompoundAssign(_, inner, _, _) =>
                inner.bit_field_width(),
            _ => None,
        }
    }

    /// C99 6.3.1.1: promotions of bit-fields depend on their *value width*,
    /// not just on the declared integer base type. Narrow unsigned int/long
    /// fields may promote to signed int. Keep the original member type/layout.
    fn integer_promotion_type(&self, target: Target) -> CType {
        let bit_width = self.bit_field_width();
        if let (Some(width), CType::Integer { unsigned, .. }) =
            (bit_width, self.ty.unqualified())
        {
            let width = u16::from(width);
            if width <= target.int_bits {
                // Signed width <= int_bits, or unsigned width < int_bits,
                // fits in signed int. A full-width unsigned field instead
                // promotes to unsigned int, even if declared unsigned long.
                return CType::Integer {
                    rank: IntRank::Int,
                    unsigned: *unsigned && width == target.int_bits,
                };
            }
        }
        target.promote(&self.ty)
    }

    fn rvalue(self) -> Self {
        let origin=self.source_span;
        // A function designator converts to a pointer to that function in
        // value contexts, except for the operand of the address-of operator.
        if self.category == Category::Function {
            let ty = CType::Pointer(Box::new(self.ty.clone()));
            return Self::value(ty, CheckedExprKind::Unary(UnOp::Address, Box::new(self)))
                .with_original_span(origin);
        }
        if self.category == Category::LValue {
            match self.ty.unqualified() {
                CType::Array(element, _) | CType::VariableArray(element, _) => Self::value(
                    CType::Pointer(element.clone()),
                    CheckedExprKind::ArrayDecay(Box::new(self)),
                ).with_original_span(origin),
                _ => {
                    // C lvalue conversion removes top-level const but keeps
                    // the pointee qualifier of any pointer value.
                    let ty = self.ty.unqualified().clone();
                    Self::value(ty, CheckedExprKind::Load(Box::new(self)))
                        .with_original_span(origin)
                }
            }
        } else {
            self
        }
    }
}

/// Evaluations owned by one declaration, each paired with a saved extent ID.
pub type RuntimeBounds = Box<[(u64, CheckedExpr)]>;

/// Private storage name for a saved VLA extent.
pub fn vla_bound_name(id: u64) -> String { format!(".Lmini_c_vla_bound_{id}") }

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedDecl {
    pub symbol_attributes: SymbolAttributes,
    pub storage: StorageClass,
    /// Declaration-time evaluation of each new variable array extent.
    /// Consumers must store these in automatic, scope-local slots before
    /// evaluating the initializer or allocating the declared object.
    pub runtime_bounds: RuntimeBounds,
    pub is_inline: bool,
    pub name: String,
    pub ty: CType,
    pub linkage: Linkage,
    /// External ELF linkage symbol or private backing symbol for a block-static object,
    /// distinct from the C source identifier.
    pub asm_label: Option<String>,
    pub initializer: Option<CheckedExpr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedAsmOperand {
    pub constraint: String,
    pub expr: CheckedExpr,
}
#[derive(Debug, Clone, PartialEq)]
pub enum CheckedStmt {
    Block(Vec<CheckedStmt>),
    Decl(CheckedDecl),
    /// Comma-separated declarations in one for-initializer share this scope.
    DeclGroup(Vec<CheckedStmt>),
    Typedef { name: String, ty: CType, runtime_bounds: RuntimeBounds },
    Tag,
    Expr(Option<CheckedExpr>),
    /// Executable opaque basic asm: never treat it as a pure expression or
    /// discard its side effects. Native effectful lowering is tracked by ASM2.
    BasicAsm { template: String, span: Span },
    /// Checked, zero-operand GCC extended asm. Memory is a compiler
    /// read/write barrier; cc is allowed only because the admitted native
    /// instructions do not modify architectural arithmetic flags.
    ExtendedAsm {
        template: String,
        outputs: Vec<CheckedAsmOperand>,
        inputs: Vec<CheckedAsmOperand>,
        clobbers: Vec<String>,
        span: Span,
    },
    Return(Option<CheckedExpr>),
    /// Source-required tail transfer; must never be lowered as an ordinary
    /// return by a backend that does not guarantee a physical tail branch.
    MustTailReturn(CheckedExpr),
    If { cond: CheckedExpr, then: Box<CheckedStmt>, otherwise: Option<Box<CheckedStmt>> },
    While { cond: CheckedExpr, body: Box<CheckedStmt> },
    /// Case and default labels remain in source order to preserve fallthrough.
    /// Dispatch uses the controlling expression after integer promotions.
    Switch { control: CheckedExpr, body: Box<CheckedStmt> },
    /// The case value has been constant-evaluated and converted to the
    /// promoted controlling integer type, so duplicate detection is exact.
    Case { value: i128, high: i128, body: Box<CheckedStmt> },
    Default(Box<CheckedStmt>),
    DoWhile { body: Box<CheckedStmt>, cond: CheckedExpr },
    For(Box<CheckedFor>),
    Break,
    Continue,
    /// Resolved in the label namespace of the enclosing function.
    Label { name: String, body: Box<CheckedStmt> },
    Goto { target: String },
}

/// Keep the relatively large for-loop payload out of the main statement enum.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckedFor {
    pub init: Option<Box<CheckedStmt>>,
    pub cond: Option<CheckedExpr>,
    pub step: Option<CheckedExpr>,
    pub body: Box<CheckedStmt>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CheckedFunction {
    pub symbol_attributes: SymbolAttributes,
    pub linkage: Linkage,
    /// A plain inline definition with external linkage supplies an external
    /// symbol only if another file-scope declaration requires it.
    pub inline_only_candidate: bool,
    pub name: String,
    pub signature: CType,
    pub params: Vec<CheckedDecl>,
    pub body: CheckedStmt,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CheckedItem {
    Declaration(CheckedDecl),
    Typedef { name: String, ty: CType },
    Tag,
    Function(CheckedFunction),
}


// This walker is intentionally structural: checked lvalue-to-rvalue conversion
// strips top-level qualifiers from its result. Use one traversal for volatile
// and atomic memory so nested pointees, operands and declarations cannot
// silently escape the native backend's explicit capability check.
impl CheckedExpr {
    fn contains_memory_qualifier(&self, has:fn(&CType)->bool)->bool {
        if has(&self.ty) {return true;}
        use CheckedExprKind as K;
        match &self.kind {
            K::StatementExpression { statements, result } =>
                statements.iter().any(|s| s.contains_memory_qualifier(has))
                || result.as_ref().is_some_and(|e| e.contains_memory_qualifier(has)),
            K::Initializer(values) => values.iter().any(|e|e.contains_memory_qualifier(has)),
            K::SparseInitializer(values) => values.iter()
                .any(|(_,e)|e.contains_memory_qualifier(has)),
            K::DeepInitializer(values) => values.iter()
                .any(|(_,e)|e.contains_memory_qualifier(has)),
            K::CompoundLiteral(inner) | K::StaticCompoundLiteral {initializer:inner,..} |
            K::Unary(_,inner) | K::BuiltinCtz(inner) | K::BuiltinBitCount(_,inner) | K::BuiltinByteSwap(_,inner) | K::BuiltinIsNan(inner) | K::BuiltinIsInfSign(inner) |
            K::BuiltinVaStart(inner) | K::BuiltinVaArg { list: inner } | K::BuiltinVaEnd(inner) | K::Convert(inner) |
            K::Load(inner) | K::ArrayDecay(inner) | K::Member(inner,_) |
            K::BitFieldMember(inner,..) => inner.contains_memory_qualifier(has),
            K::BuiltinVaCopy { dest, src } =>
                dest.contains_memory_qualifier(has) || src.contains_memory_qualifier(has),
            K::BuiltinAtomic(checked) => checked.operands.iter()
                .any(|e|e.contains_memory_qualifier(has)),
            K::BuiltinUnreachable => false,
            K::BuiltinBitManip(_,_,operands) => operands.iter()
                .any(|e|e.contains_memory_qualifier(has)),
            K::Binary(_,a,b) | K::Comma(a,b) | K::Assign(a,b) =>
                a.contains_memory_qualifier(has) || b.contains_memory_qualifier(has),
            K::Conditional(a,b,c) => a.contains_memory_qualifier(has)
                || b.contains_memory_qualifier(has) || c.contains_memory_qualifier(has),
            K::CompoundAssign(_,a,b,computation_ty) => has(computation_ty)
                || a.contains_memory_qualifier(has) || b.contains_memory_qualifier(has),
            K::Update {target,computation_ty,..} =>
                has(computation_ty) || target.contains_memory_qualifier(has),
            K::Call(callee,args) => callee.contains_memory_qualifier(has)
                || args.iter().any(|e|e.contains_memory_qualifier(has)),
            K::Literal(_) | K::FloatLiteral(_) | K::EnumConstant(_) |
            K::StringLiteral(_) | K::Name(_) => false,
        }
    }
}
impl CheckedDecl {
    fn contains_memory_qualifier(&self,has:fn(&CType)->bool)->bool {
        has(&self.ty) || self.runtime_bounds.iter().any(|(_, e)| e.contains_memory_qualifier(has)) || self.initializer.as_ref()
            .is_some_and(|e|e.contains_memory_qualifier(has))
    }
}
impl CheckedStmt {
    fn contains_memory_qualifier(&self,has:fn(&CType)->bool)->bool {
        match self {
            Self::Block(stmts) => stmts.iter().any(|s|s.contains_memory_qualifier(has)),
            Self::Decl(decl) => decl.contains_memory_qualifier(has),
            Self::DeclGroup(stmts) => stmts.iter().any(|s| s.contains_memory_qualifier(has)),
            Self::Typedef {ty,runtime_bounds,..} => has(ty) || runtime_bounds.iter().any(|(_, e)| e.contains_memory_qualifier(has)),
            Self::Expr(expr) | Self::Return(expr) => expr.as_ref()
                .is_some_and(|e|e.contains_memory_qualifier(has)),
            Self::MustTailReturn(expr) => expr.contains_memory_qualifier(has),
            Self::ExtendedAsm {outputs,inputs,..} => outputs.iter().chain(inputs)
                .any(|op|op.expr.contains_memory_qualifier(has)),
            Self::If {cond,then,otherwise} => cond.contains_memory_qualifier(has)
                || then.contains_memory_qualifier(has)
                || otherwise.as_ref().is_some_and(|s|s.contains_memory_qualifier(has)),
            Self::While {cond,body} | Self::Switch {control:cond,body} |
            Self::DoWhile {cond,body} => cond.contains_memory_qualifier(has)
                || body.contains_memory_qualifier(has),
            Self::Case {body,..} | Self::Default(body) | Self::Label {body,..} =>
                body.contains_memory_qualifier(has),
            Self::For(f) => f.init.as_ref().is_some_and(|s|s.contains_memory_qualifier(has))
                || f.cond.as_ref().is_some_and(|e|e.contains_memory_qualifier(has))
                || f.step.as_ref().is_some_and(|e|e.contains_memory_qualifier(has))
                || f.body.contains_memory_qualifier(has),
            Self::Tag | Self::BasicAsm {..} | Self::Break | Self::Continue |
            Self::Goto {..} => false,
        }
    }
}
impl CheckedItem {
    pub fn contains_memory_qualifier(&self,has:fn(&CType)->bool)->bool {
        match self {
            Self::Declaration(decl) => decl.contains_memory_qualifier(has),
            Self::Typedef {ty,..} => has(ty),
            Self::Function(f) => has(&f.signature)
                || f.params.iter().any(|p|p.contains_memory_qualifier(has))
                || f.body.contains_memory_qualifier(has),
            Self::Tag => false,
        }
    }
    /// Check all volatile types, even behind pointer expressions or in nested
    /// declarations; existing reference lowering is not volatile-safe.
    pub fn contains_volatile_type(&self)->bool {
        self.contains_memory_qualifier(CType::contains_volatile)
    }
    /// Check all C11 atomic qualified storage, including pointer pointees.
    /// Code generators that can transport opaque pointers should consult
    /// `CType::contains_atomic_by_value` for actual atomic storage/effects.
    pub fn contains_atomic_type(&self)->bool {
        self.contains_memory_qualifier(CType::contains_atomic)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind { Object, Function, Typedef, Enumerator }

#[derive(Debug, Clone)]
pub struct Symbol {
    // Only set on local placeholders in diagnostic-only recovery.
    recovery_invalid: bool,
    pub ty: CType,
    pub kind: SymbolKind,
    pub linkage: Linkage,
    pub defined: bool,
    pub asm_label: Option<String>,
    pub enum_value: Option<i128>,
    /// C register object: the address of this object cannot be computed.
    pub is_register: bool,
    /// Unique backing name when source scope starts after an initializer.
    local_name: Option<String>,
    /// C thread storage duration, independently of linkage.
    pub is_thread_local: bool,
    // For old-style definitions, retain the promoted ABI separately from the visible C type.
    old_style_signature: Option<CType>,
    // Only file-scope function declarations contribute to C99 6.7.4.
    non_inline_or_extern: bool,
    inline_declaration: Option<Box<InlineDeclaration>>,
}

#[derive(Debug, Clone)]
struct InlineDeclaration {
    span: Span,
    body_violation: Option<Diagnostic>,
}

#[derive(Clone)]
struct TagEntry {
    kind: TagKind,
    identity: u64,
    complete: Option<CType>,
}

/// Lexically nearest active switch. Cases inside nested loops/blocks belong
/// to it; a nested switch has an independent label namespace.
#[derive(Clone)]
struct SwitchContext {
    control_type: CType,
    seen_cases: BTreeMap<i128,i128>,
    seen_default: bool,
    vm_region: usize,
}

/// Checked expressions carry their converted value types and lvalue category.
/// Scopes and persistent file symbols are local to this Checker instance.
pub struct Checker {
    target: Target,
    next_tag_identity: Cell<u64>,
    saw_atomic_aggregate: Cell<bool>,
    next_static_compound_identity: Cell<u64>,
    next_block_static_identity: u64,
    next_inferred_local_identity: u64,
    /// Independent tag namespace, parallel to ordinary identifier scopes.
    tags: RefCell<Vec<HashMap<String, TagEntry>>>,
    /// Stable definition lookup independent of currently visible shadowing tags.
    tag_definitions: RefCell<HashMap<u64, CType>>,
    /// Lazy name-to-slot indexes for immutable aggregate layouts, keyed by
    /// nominal record identity so clones, qualifiers and nested references
    /// share one immutable member list and lookup table.
    member_indices: RefCell<HashMap<u64, HashMap<String, usize>>>,
    /// Resolved common specifiers for comma declaration groups. Keeps one
    /// nominal identity for an inline aggregate/enum definition shared by
    /// several declarators.
    declaration_groups: RefCell<HashMap<u64, CType>>,
    globals: HashMap<String, Symbol>,
    symbol_attributes: HashMap<String, SymbolAttributes>,
    next_vla_bound: u64,
    capturing_vla_bounds: Option<Vec<(u64, CheckedExpr)>>,
    vm_scopes: vm_scope::VmScopes,
    checking_inline_body: bool,
    inline_body_violation: RefCell<Option<Diagnostic>>,
    locals: Vec<HashMap<String, Symbol>>,
    result_ty: Option<CType>,
    /// Exact fixed source signature while checking one function body. This
    /// prevents a musttail return from merely checking its result type.
    current_signature: Option<CType>,
    loop_depth: usize,
    expr_depth: usize,
    stmt_depth: usize,
    switches: Vec<SwitchContext>,
    /// Function-scope label namespace, separate from ordinary identifiers/tags.
    function_labels: HashMap<String, Span>,
    // Enabled only by the recovery API. Normal compilation has no
    // transactional logging or symbol-table copying overhead.
    rollback_log: Option<HashMap<String, Option<Symbol>>>,
    tag_rollback_log: RefCell<Option<TagRollbackLog>>,
    // One undo map per active statement. Changes are recorded in every
    // ancestor map as well, so a failing enclosing statement can roll back
    // successful nested declarations without losing earlier symbol values.
    statement_undo: Vec<HashMap<String, Option<Symbol>>>,
    recovery_errors: Option<Vec<Diagnostic>>,
    recovery_damaged_item: bool,
    recovery_dependency: Cell<bool>,
    recovery_item_invalid: bool,
    recovery_invalid_globals: HashMap<String, Symbol>,
    recovery_limit: usize,
    warning_policy: WarningPolicy,
    #[cfg(test)]
    builtin_dispatch_entries: usize,
    #[cfg(test)]
    shadow_scope_probes: Cell<usize>,
    #[cfg(test)]
    member_index_builds: Cell<usize>,
    #[cfg(test)]
    member_index_build_scans: Cell<usize>,
    #[cfg(test)]
    member_index_lookups: Cell<usize>,
    #[cfg(test)]
    member_linear_comparisons: Cell<usize>,
    #[cfg(test)]
    complete_record_type_calls: Cell<usize>,
    #[cfg(test)]
    initializer_shallow_scans: Cell<usize>,
    #[cfg(test)]
    initializer_deep_scans: Cell<usize>,
    pack_policy: std::rc::Rc<RefCell<mini_c_syntax::pack::SourcePackPolicy>>,
    // Suppress runtime operator warnings while checking definitely unevaluated operands.
    suppress_operator_warnings: bool,
    emitted_warnings: Vec<ReportedDiagnostic>,
    conversion_warnings: RefCell<Vec<ReportedDiagnostic>>,
    warning_scopes: RefCell<Vec<HashMap<String, UsageBinding>>>,
}

struct TagRollbackLog {
    base_depth: usize,
    tags: HashMap<(usize, String), Option<TagEntry>>,
    definitions: HashMap<u64, Option<CType>>,
    declaration_groups: HashMap<u64, Option<CType>>,
}

#[derive(Default)]
struct InitializerTrieNode {
    children: HashMap<usize, usize>,
    entry: Option<usize>,
}

/// Active deep-initializer leaf writes indexed by their subobject path.
/// Removed writes are tombstoned and dropped immediately; surviving writes
/// keep their chronological source order without rescanning all prior paths.
struct InitializerPathIndex {
    nodes: Vec<InitializerTrieNode>,
    entries: Vec<(Vec<usize>, Option<CheckedExpr>)>,
    #[cfg(test)]
    scans: usize,
}

impl InitializerPathIndex {
    fn new() -> Self {
        Self {
            nodes: vec![InitializerTrieNode::default()],
            entries: Vec::new(),
            #[cfg(test)]
            scans: 0,
        }
    }

    fn prefix_has_non_string_aggregate(&mut self, path: &[usize]) -> bool {
        let mut node = 0usize;
        for (depth, &slot) in path.iter().enumerate() {
            let Some(&child) = self.nodes[node].children.get(&slot) else {
                return false;
            };
            node = child;
            if depth + 1 == path.len() {
                break;
            }
            #[cfg(test)]
            {
                self.scans += 1;
            }
            if let Some(entry) = self.nodes[node].entry {
                if let Some((_, Some(checked))) = self.entries.get(entry) {
                    if matches!(
                        checked.ty.unqualified(),
                        CType::Struct { .. } | CType::Union { .. } | CType::Array(..)
                    ) && !matches!(checked.kind, CheckedExprKind::StringLiteral(_)) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn take_subtree(&mut self, root: usize) {
        let mut stack = vec![root];
        while let Some(index) = stack.pop() {
            #[cfg(test)]
            {
                self.scans += 1;
            }
            let (entry, children) = {
                let node = &mut self.nodes[index];
                (node.entry.take(), std::mem::take(&mut node.children))
            };
            if let Some(entry) = entry {
                let _ = self.entries[entry].1.take();
                #[cfg(test)]
                {
                    self.scans += 1;
                }
            }
            stack.extend(children.into_values());
        }
    }

    fn remove_path_subtree(&mut self, path: &[usize]) {
        if path.is_empty() {
            return;
        }
        let mut node = 0usize;
        for (depth, &slot) in path.iter().enumerate() {
            #[cfg(test)]
            {
                self.scans += 1;
            }
            let Some(&child) = self.nodes[node].children.get(&slot) else {
                return;
            };
            if depth + 1 == path.len() {
                self.nodes[node].children.remove(&slot);
                self.take_subtree(child);
                return;
            }
            node = child;
        }
    }

    fn remove_union_siblings(&mut self, ty: &CType, path: &[usize]) {
        let mut node = 0usize;
        let mut current = ty;
        for &slot in path {
            if matches!(current.unqualified(), CType::Union { .. }) {
                let others: Vec<usize> = self.nodes[node].children.iter()
                    .filter_map(|(key, child)| (*key != slot).then_some(*child))
                    .collect();
                if !others.is_empty() {
                    #[cfg(test)]
                    {
                        self.scans += 1;
                    }
                    self.nodes[node].children.retain(|key, _| *key == slot);
                    for child in others {
                        self.take_subtree(child);
                    }
                }
            }
            let Some(&child) = self.nodes[node].children.get(&slot) else {
                return;
            };
            node = child;
            current = match current.unqualified() {
                CType::Struct { members, .. } | CType::Union { members, .. } =>
                    match members.get(slot) {
                        Some(member) => &member.ty,
                        None => return,
                    },
                CType::Array(element, _) => element.as_ref(),
                _ => return,
            };
        }
    }

    fn remove_exact_entry(&mut self, path: &[usize]) {
        let mut node = 0usize;
        for &slot in path {
            let Some(&child) = self.nodes[node].children.get(&slot) else {
                return;
            };
            node = child;
        }
        if let Some(entry) = self.nodes[node].entry.take() {
            let _ = self.entries[entry].1.take();
        }
    }

    fn remove_overridden(&mut self, ty: &CType, path: &[usize]) {
        self.remove_union_siblings(ty, path);
        self.remove_path_subtree(path);
    }

    fn remove_leaf_overrides(&mut self, ty: &CType, path: &[usize]) {
        self.remove_union_siblings(ty, path);
        self.remove_exact_entry(path);
    }

    fn insert_leaf(&mut self, path: Vec<usize>, checked: CheckedExpr) {
        let mut node = 0usize;
        for &slot in &path {
            let next = match self.nodes[node].children.get(&slot).copied() {
                Some(child) => child,
                None => {
                    let child = self.nodes.len();
                    self.nodes.push(InitializerTrieNode::default());
                    self.nodes[node].children.insert(slot, child);
                    child
                }
            };
            node = next;
        }
        let entry = self.entries.len();
        self.entries.push((path, Some(checked)));
        if let Some(previous) = self.nodes[node].entry.replace(entry) {
            let _ = self.entries[previous].1.take();
        }
    }
}

impl Checker {
    pub fn new(target: Target) -> Result<Self, Diagnostic> {
        Ok(Self { target: target.validate()?, next_tag_identity: Cell::new(1), saw_atomic_aggregate: Cell::new(false), next_static_compound_identity: Cell::new(1), next_block_static_identity: 1, next_inferred_local_identity: 0, tags: RefCell::new(vec![HashMap::new()]), tag_definitions: RefCell::new(HashMap::new()), member_indices: RefCell::new(HashMap::new()), declaration_groups: RefCell::new(HashMap::new()), globals: HashMap::new(), symbol_attributes: HashMap::new(), next_vla_bound: 0, capturing_vla_bounds: None, vm_scopes: vm_scope::VmScopes::default(), checking_inline_body: false, inline_body_violation: RefCell::new(None), locals: Vec::new(), result_ty: None, current_signature: None, loop_depth: 0, expr_depth: 0, stmt_depth: 0, switches: Vec::new(), function_labels: HashMap::new(), rollback_log: None, tag_rollback_log: RefCell::new(None), statement_undo: Vec::new(),
            recovery_errors: None, recovery_damaged_item: false, recovery_dependency: Cell::new(false), recovery_item_invalid: false,
            recovery_invalid_globals: HashMap::new(), recovery_limit: 0,
            warning_policy: WarningPolicy::default(),
            #[cfg(test)]
            builtin_dispatch_entries: 0,
            #[cfg(test)]
            shadow_scope_probes: Cell::new(0),
            #[cfg(test)]
            member_index_builds: Cell::new(0),
            #[cfg(test)]
            member_index_build_scans: Cell::new(0),
            #[cfg(test)]
            member_index_lookups: Cell::new(0),
            #[cfg(test)]
            member_linear_comparisons: Cell::new(0),
            #[cfg(test)]
            complete_record_type_calls: Cell::new(0),
            #[cfg(test)]
            initializer_shallow_scans: Cell::new(0),
            #[cfg(test)]
            initializer_deep_scans: Cell::new(0),
            pack_policy: std::rc::Rc::new(RefCell::new(mini_c_syntax::pack::SourcePackPolicy::default())),
            suppress_operator_warnings: false, emitted_warnings: Vec::new(),
            conversion_warnings: RefCell::new(Vec::new()),
            warning_scopes: RefCell::new(Vec::new()) })
    }

    /// Set policy before checking items. Warnings never change semantic acceptance.
    pub fn set_warning_policy(&mut self, policy: WarningPolicy) {
        self.warning_policy = policy;
    }

    /// Set `#pragma pack` policy before checking items.
    pub fn set_pack_policy(&mut self, policy: mini_c_syntax::pack::SourcePackPolicy) {
        self.pack_policy = std::rc::Rc::new(RefCell::new(policy));
    }

    /// Share a live `#pragma pack` policy updated by a streaming token source.
    pub fn set_shared_pack_policy(&mut self, policy: std::rc::Rc<RefCell<mini_c_syntax::pack::SourcePackPolicy>>) {
        self.pack_policy = policy;
    }

    /// Retrieve diagnostics emitted by successfully checked items.
    pub fn take_warnings(&mut self) -> Vec<ReportedDiagnostic> {
        let mut reports = std::mem::take(&mut self.emitted_warnings);
        reports.extend(std::mem::take(self.conversion_warnings.get_mut()));
        reports.sort_by_key(|report| report.diagnostic.span.lo);
        reports
    }

    /// GCC-compatible -Wimplicit-int diagnostic for a legacy declaration
    /// whose omitted type specifier the parser defaulted to `int`
    /// (bingordo/compiler#10663). Strict ISO modes reject the spelling in
    /// the parser, so only accepted legacy declarations reach this producer.
    fn warn_implicit_int(&mut self, span: Span, name: &str, definition: bool) {
        if !self.warning_policy.enabled("implicit-int") { return; }
        let message = if definition {
            format!("return type defaults to 'int' in definition of '{name}'")
        } else {
            format!("type defaults to 'int' in declaration of '{name}'")
        };
        self.emitted_warnings.push(ReportedDiagnostic::warning(
            Diagnostic::semantic(span, message),
            "implicit-int",
        ));
    }

    pub fn global(&self, name: &str) -> Option<&Symbol> { self.globals.get(name) }

    fn record_function_specifier(&mut self, name: &str, is_inline: bool, storage: StorageClass, span: Span) {
        let symbol = self.globals.get_mut(name).expect("registered function");
        symbol.non_inline_or_extern |= !is_inline || storage == StorageClass::Extern;
        if is_inline && symbol.linkage == Linkage::External {
            symbol.inline_declaration.get_or_insert_with(|| Box::new(InlineDeclaration {
                span, body_violation: None,
            }));
        }
    }

    fn note_inline_violation(&self, span: Span, message: impl FnOnce() -> String) {
        if self.checking_inline_body {
            let mut violation = self.inline_body_violation.borrow_mut();
            if violation.is_none() {
                *violation = Some(type_error(span, message()));
            }
        }
    }

    /// Previously consumed spans that may be used by the final inline
    /// constraints of this global. A streaming diagnostic consumer retains
    /// these before dropping the active item's origin records.
    pub fn deferred_inline_diagnostic_spans(&self, name: &str) -> [Option<Span>; 2] {
        let Some(inline) = self.globals.get(name)
            .and_then(|symbol| symbol.inline_declaration.as_deref()) else { return [None; 2]; };
        [Some(inline.span), inline.body_violation.as_ref().map(|error| error.span)]
    }

    /// Complete constraints whose meaning depends on later file declarations.
    /// No checked function ASTs need to survive semantic checking.
    pub fn finish_translation_unit(&self) -> Result<(), Diagnostic> {
        let error = self.globals.iter().filter_map(|(name, symbol)| {
            let inline = symbol.inline_declaration.as_ref()?;
            if !symbol.defined {
                Some(type_error(inline.span, format!("inline function '{name}' requires a definition in this translation unit")))
            } else if !symbol.non_inline_or_extern {
                inline.body_violation.clone()
            } else { None }
        }).min_by(|a,b| (a.span.lo, &a.message).cmp(&(b.span.lo, &b.message)));
        error.map_or(Ok(()), Err)
    }

    /// Query the completed file-scope type after all external declarations.
    /// Incomplete tagged tentative objects may acquire their layout later
    /// without an explicit object redeclaration.
    pub fn completed_global_type(&self, name: &str) -> Option<CType> {
        let symbol = self.global(name)?;
        self.try_complete_tag_type(symbol.ty.clone()).ok()
    }
    pub fn target(&self) -> Target { self.target }

    fn lookup(&self, name: &str) -> Option<&Symbol> {
        self.locals.iter().rev().find_map(|scope| scope.get(name))
            .or_else(|| self.globals.get(name))
            .or_else(|| if self.recovery_errors.is_some() {
                self.recovery_invalid_globals.get(name)
            } else { None })
    }

    // Invalid bindings shadow outer valid names, but must never provide a
    // type to the ordinary semantic checker or reach a checked expression.
    fn check_recovery_binding(&self, symbol: &Symbol, span: Span) -> Result<(), Diagnostic> {
        if symbol.recovery_invalid {
            debug_assert!(self.recovery_errors.is_some());
            self.recovery_dependency.set(true);
            return Err(type_error(span, "dependent on an invalid declaration"));
        }
        Ok(())
    }

    fn invalid_recovery_symbol(kind: SymbolKind) -> Symbol {
        Symbol {
            recovery_invalid: true, ty: CType::Void, kind,
            linkage: Linkage::None, defined: false, asm_label: None,
            enum_value: None, is_register: false, local_name: None,
            is_thread_local: false, old_style_signature: None,
            non_inline_or_extern: false, inline_declaration: None,
        }
    }

    fn remember_invalid_local(&mut self, statement: &Stmt) {
        let (decl, kind) = match statement {
            Stmt::Decl(decl) => (decl, SymbolKind::Object),
            Stmt::Typedef(decl) => (decl, SymbolKind::Typedef),
            _ => return,
        };
        // A rejected redeclaration must not replace a valid existing binding.
        self.locals.last_mut().expect("recovery local scope")
            .entry(decl.name.clone()).or_insert_with(|| Self::invalid_recovery_symbol(kind));
    }

    fn begin_tag_transaction(&self) {
        let base_depth = self.tags.borrow().len();
        let previous = self.tag_rollback_log.replace(Some(TagRollbackLog {
            base_depth,
            tags: HashMap::new(),
            definitions: HashMap::new(),
            declaration_groups: HashMap::new(),
        }));
        assert!(previous.is_none(), "nested semantic tag transactions are unsupported");
    }

    fn finish_tag_transaction(&self, rollback: bool) {
        let log = self.tag_rollback_log.take().expect("tag transaction log");
        if rollback {
            let mut tags = self.tags.borrow_mut();
            tags.truncate(log.base_depth);
            for ((scope_idx, name), previous) in log.tags {
                match previous {
                    Some(entry) => { tags[scope_idx].insert(name, entry); }
                    None => { tags[scope_idx].remove(&name); }
                }
            }
            drop(tags);
            let mut definitions = self.tag_definitions.borrow_mut();
            for (identity, previous) in log.definitions {
                match previous {
                    Some(ty) => { definitions.insert(identity, ty); }
                    None => { definitions.remove(&identity); }
                }
            }
            drop(definitions);
            let mut groups = self.declaration_groups.borrow_mut();
            for (group, previous) in log.declaration_groups {
                match previous {
                    Some(ty) => { groups.insert(group, ty); }
                    None => { groups.remove(&group); }
                }
            }
        }
    }

    fn insert_tag_entry(&self, name: String, entry: TagEntry) {
        let mut tags = self.tags.borrow_mut();
        let scope_idx = tags.len().checked_sub(1).expect("tag scope");
        let previous = tags[scope_idx].insert(name.clone(), entry);
        drop(tags);
        if let Some(log) = self.tag_rollback_log.borrow_mut().as_mut() {
            if scope_idx < log.base_depth {
                log.tags.entry((scope_idx, name)).or_insert(previous);
            }
        }
    }

    fn insert_tag_definition(&self, identity: u64, ty: CType) {
        let previous = self.tag_definitions.borrow_mut().insert(identity, ty);
        if let Some(log) = self.tag_rollback_log.borrow_mut().as_mut() {
            log.definitions.entry(identity).or_insert(previous);
        }
    }

    fn insert_declaration_group(&self, group: u64, ty: CType) {
        let previous = self.declaration_groups.borrow_mut().insert(group, ty);
        if let Some(log) = self.tag_rollback_log.borrow_mut().as_mut() {
            log.declaration_groups.entry(group).or_insert(previous);
        }
    }

    fn pop_tag_scope(&self) {
        let scope = self.tags.borrow_mut().pop().expect("tag scope");
        let mut definitions = self.tag_definitions.borrow_mut();
        let mut log = self.tag_rollback_log.borrow_mut();
        for entry in scope.values() {
            let previous = definitions.remove(&entry.identity);
            if let Some(log) = log.as_mut() {
                log.definitions.entry(entry.identity).or_insert(previous);
            }
        }
    }

    fn new_tag_identity(&self) -> u64 {
        let id = self.next_tag_identity.get();
        self.next_tag_identity.set(id.saturating_add(1));
        id
    }

    fn lookup_tag(&self, kind: TagKind, name: &str, span: Span)
        -> Result<Option<u64>, Diagnostic>
    {
        let tags = self.tags.borrow();
        for scope in tags.iter().rev() {
            if let Some(entry) = scope.get(name) {
                if entry.kind != kind {
                    return Err(type_error(span, format!("conflicting tag kind for '{name}'")));
                }
                // Only the stable identity is needed here. Never clone the
                // complete aggregate layout on every tag reference.
                return Ok(Some(entry.identity));
            }
        }
        Ok(None)
    }

    fn reference_tag(&self, kind: TagKind, name: &str, span: Span)
        -> Result<CType, Diagnostic>
    {
        let identity = if let Some(identity) = self.lookup_tag(kind, name, span)? {
            identity
        } else {
            let identity = self.new_tag_identity();
            self.insert_tag_entry(name.to_owned(), TagEntry {
                kind, identity, complete: None,
            });
            identity
        };
        Ok(CType::TagRef { kind, name: name.to_owned(), identity })
    }

    fn declare_tag_only(&mut self, ty: &Type, span: Span) -> Result<(), Diagnostic> {
        match ty {
            Type::TagRef(kind, name) => {
                let current = self.tags.borrow().last().expect("tag scope")
                    .get(name).cloned();
                if let Some(entry) = current {
                    if entry.kind != *kind {
                        return Err(type_error(span, format!("conflicting tag kind for '{name}'")));
                    }
                } else {
                    let identity = self.new_tag_identity();
                    self.insert_tag_entry(name.clone(), TagEntry {
                        kind: *kind, identity, complete: None,
                    });
                }
                Ok(())
            }
            Type::Struct { .. } | Type::Union { .. } | Type::AggregateAligned(..) | Type::Enum { .. } => {
                self.resolve(ty, span)?;
                Ok(())
            }
            _ => Err(type_error(span, "tag declaration requires struct or union")),
        }
    }

    fn complete_tag_type(&self, ty: CType, span: Span) -> Result<CType, Diagnostic> {
        match ty {
            CType::Qualified(inner) => Ok(self.complete_tag_type(*inner, span)?.with_const()),
            CType::Volatile(inner) => Ok(self.complete_tag_type(*inner, span)?.with_volatile()),
            CType::Atomic(inner) => Ok(self.complete_tag_type(*inner, span)?.with_atomic()),
            CType::TagRef { name, identity, .. } => self.tag_definitions.borrow()
                .get(&identity).cloned().ok_or_else(|| type_error(span,
                    format!("incomplete struct, union or enum tag '{name}'"))),
            CType::Array(element, count) => Ok(CType::Array(
                Box::new(self.complete_tag_type(*element, span)?), count)),
            CType::VariableArray(element, id) => Ok(CType::VariableArray(
                Box::new(self.complete_tag_type(*element, span)?), id)),
            other @ (CType::Struct { .. } | CType::Union { .. }) => {
                #[cfg(test)]
                self.complete_record_type_calls
                    .set(self.complete_record_type_calls.get() + 1);
                Ok(other)
            }
            other => Ok(other),
        }
    }

    /// Complete a member-selection base once. Already complete struct/union
    /// types keep their existing layout and qualifiers without re-entering
    /// tag completion or cloning their member vector.
    fn complete_member_object_type(&self, ty: CType, span: Span) -> Result<CType, Diagnostic> {
        if matches!(ty.unqualified(), CType::Struct { .. } | CType::Union { .. }) {
            Ok(ty)
        } else {
            self.complete_tag_type(ty, span)
        }
    }

    /// Resolve one named member slot in an immutable aggregate layout.
    /// Large records build a name-to-slot map once per nominal identity;
    /// small records retain the allocation-free linear scan.
    fn aggregate_member_slot(
        &self, identity: u64, members: &[StructMember], name: &str,
    ) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        if identity != 0 && members.len() >= MEMBER_INDEX_THRESHOLD {
            {
                let indices = self.member_indices.borrow();
                if let Some(slot) = indices.get(&identity)
                    .and_then(|index| index.get(name).copied())
                {
                    #[cfg(test)]
                    self.member_index_lookups
                        .set(self.member_index_lookups.get() + 1);
                    return Some(slot);
                }
            }
            let mut index = HashMap::with_capacity(members.len());
            for (slot, member) in members.iter().enumerate() {
                #[cfg(test)]
                self.member_index_build_scans
                    .set(self.member_index_build_scans.get() + 1);
                if !member.name.is_empty() {
                    // First named occurrence wins, matching linear `find`.
                    index.entry(member.name.clone()).or_insert(slot);
                }
            }
            let slot = index.get(name).copied();
            self.member_indices.borrow_mut().insert(identity, index);
            #[cfg(test)]
            {
                self.member_index_builds.set(self.member_index_builds.get() + 1);
                self.member_index_lookups.set(self.member_index_lookups.get() + 1);
            }
            return slot;
        }
        #[cfg(test)]
        let mut comparisons = 0usize;
        let slot = members.iter().position(|member| {
            #[cfg(test)]
            {
                comparisons += 1;
            }
            member.name == name
        });
        #[cfg(test)]
        self.member_linear_comparisons
            .set(self.member_linear_comparisons.get() + comparisons);
        slot
    }

    fn try_complete_tag_type(&self, ty: CType) -> Result<CType, Diagnostic> {
        match ty {
            CType::Qualified(inner) => Ok(self.try_complete_tag_type(*inner)?.with_const()),
            CType::Volatile(inner) => Ok(self.try_complete_tag_type(*inner)?.with_volatile()),
            CType::Atomic(inner) => Ok(self.try_complete_tag_type(*inner)?.with_atomic()),
            CType::TagRef { kind, name, identity } => Ok(self.tag_definitions.borrow()
                .get(&identity).cloned()
                .unwrap_or(CType::TagRef { kind, name, identity })),
            CType::Array(element, count) => Ok(CType::Array(
                Box::new(self.try_complete_tag_type(*element)?), count)),
            CType::VariableArray(element, id) => Ok(CType::VariableArray(
                Box::new(self.try_complete_tag_type(*element)?), id)),
            CType::UnprototypedFunction { result } => Ok(CType::UnprototypedFunction {
                result: Box::new(self.try_complete_tag_type(*result)?),
            }),
            CType::Function { result, params } => Ok(CType::Function {
                result: Box::new(self.try_complete_tag_type(*result)?),
                params: params.into_iter()
                    .map(|ty| self.try_complete_tag_type(ty))
                    .collect::<Result<Vec<_>, _>>()?,
            }),
            CType::VariadicFunction { result, params } => Ok(CType::VariadicFunction {
                result: Box::new(self.try_complete_tag_type(*result)?),
                params: params.into_iter()
                    .map(|ty| self.try_complete_tag_type(ty))
                    .collect::<Result<Vec<_>, _>>()?,
            }),
            other => Ok(other),
        }
    }

    fn define_enumerator(
        &mut self, name: &str, value: i128, ty: CType, span: Span,
    ) -> Result<(), Diagnostic> {
        if self.locals.is_empty() {
            self.declare_global(name, ty, SymbolKind::Enumerator,
                true, StorageClass::Default, span)?;
            self.globals.get_mut(name).expect("registered enumerator").enum_value = Some(value);
        } else {
            self.define_local(name, ty, SymbolKind::Enumerator,
                Linkage::None, false, span)?;
            self.locals.last_mut().expect("local scope")
                .get_mut(name).expect("registered enumerator").enum_value = Some(value);
        }
        Ok(())
    }

    /// Preserve atomic qualification on scalar storage and layout-checked
    /// one-byte aggregate declarations. Executable aggregate uses remain gated.
    /// Runtime access lowering is a separate capability gate.
    fn atomic_object_type(&self, base:CType, span:Span)->Result<CType,Diagnostic>{
        if base.is_atomic() {
            return Err(type_error(span,"duplicate C11 _Atomic qualification"));
        }
        if !matches!(base.unqualified(), CType::Integer { .. } | CType::Pointer(_)) {
            // A complete one-byte aggregate has no extra alignment or
            // representation rounding in the current target data models.
            // A complete 16-byte aggregate without nested atomics is admitted
            // for pointer transport and __atomic_compare_exchange_n; all other
            // storage/access uses remain gated by saw_atomic_aggregate.
            if matches!(base.unqualified(), CType::Struct { .. } | CType::Union { .. })
                && !base.contains_atomic()
                && ((base.size_bytes(self.target) == Some(1)
                    && base.align_bytes(self.target) == Some(1))
                    || (base.size_bytes(self.target) == Some(16)
                        && base
                            .align_bytes(self.target)
                            .is_some_and(u64::is_power_of_two)))
            {
                self.saw_atomic_aggregate.set(true);
                return Ok(base.with_atomic());
            }
            return Err(type_error(span,
                "C11 _Atomic requires supported scalar, one-byte aggregate, or 16-byte aggregate layout"));
        }
        let bytes=base.size_bytes(self.target)
            .ok_or_else(||type_error(span,"C11 _Atomic requires complete scalar storage"))?;
        let align=base.align_bytes(self.target)
            .ok_or_else(||type_error(span,"C11 _Atomic requires naturally aligned storage"))?;
        if !matches!(bytes,1|2|4|8) || align<bytes || !align.is_power_of_two() {
            return Err(type_error(span,"unsupported C11 _Atomic width or alignment"));
        }
        Ok(base.with_atomic())
    }

    fn resolve(&mut self, ty: &Type, span: Span) -> Result<CType, Diagnostic> {
        Ok(match ty {
            Type::AutoType => return Err(type_error(span,"__auto_type requires an inferred local declaration")),
            Type::DeclarationGroup { group, ty } => {
                let cached=self.declaration_groups.borrow().get(group).cloned();
                if let Some(resolved)=cached { return Ok(resolved); }
                let resolved=self.resolve(ty, span)?;
                self.insert_declaration_group(*group, resolved.clone());
                resolved
            }
            Type::TypeOfType(inner) => {
                let ty=self.resolve(inner,span)?;
                if ty.is_variably_modified() {
                    return Err(type_error(span,"variably modified typeof requires evaluated bounds"));
                }
                ty
            }
            Type::TypeOfExpr(expr) => {
                // Unlike auto_type, typeof preserves array, function and
                // top-level qualified lvalue types. The checked operand is
                // discarded, so ordinary side effects cannot reach lowering.
                let checked=self.check_expr(expr,span)?;
                if matches!(checked.kind,CheckedExprKind::BitFieldMember(..)) {
                    return Err(type_error(span,"typeof cannot name a bit-field type"));
                }
                if checked.ty.is_variably_modified() {
                    return Err(type_error(span,"variably modified typeof requires evaluated bounds"));
                }
                checked.ty
            }
            Type::Atomic(inner) => {
                let base=self.resolve(inner,span)?;
                if base.is_const() || base.is_volatile() {
                    return Err(type_error(span, "_Atomic applied to a qualified type"));
                }
                self.atomic_object_type(base,span)?
            }
            Type::Qualified(inner, qualifiers) => {
                let base = self.resolve(inner, span)?;
                if qualifiers.is_restrict && !matches!(base.unqualified(), CType::Pointer(pointee)
                    if !matches!(pointee.unqualified(), CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. })) {
                    return Err(type_error(span, "restrict requires a pointer object type"));
                }
                if (qualifiers.is_const || qualifiers.is_volatile)
                    && matches!(base.unqualified(),
                        CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. })
                {
                    return Err(type_error(span,
                        "const/volatile cannot qualify a function type"));
                }
                let base = if qualifiers.is_atomic {
                    self.atomic_object_type(base,span)?
                } else {base};
                let base = if qualifiers.is_const { base.with_const() } else { base };
                if qualifiers.is_volatile { base.with_volatile() } else { base }
            }
            Type::BuiltinVaList => {
                // x86-64 SysV GCC: typedef struct __va_list_tag {
                //   unsigned int gp_offset, fp_offset;
                //   void *overflow_arg_area, *reg_save_area;
                // } __builtin_va_list[1];
                // This must remain an array and decay to a tag pointer in
                // function parameters, not be modeled as an ordinary void*.
                if self.target.int_bits != 32 || self.target.long_bits != 64
                    || self.target.pointer_bits != 64 {
                    return Err(type_error(span,
                        "__builtin_va_list requires the x86-64 SysV LP64 data model"));
                }
                let u32_ty = CType::Integer { rank: IntRank::Int, unsigned: true };
                let void_ptr = CType::Pointer(Box::new(CType::Void));
                let mut tag = types::layout_struct(
                    Some("__va_list_tag".to_owned()),
                    vec![
                        ("gp_offset".to_owned(), u32_ty.clone()),
                        ("fp_offset".to_owned(), u32_ty),
                        ("overflow_arg_area".to_owned(), void_ptr.clone()),
                        ("reg_save_area".to_owned(), void_ptr),
                    ],
                    self.target,
                ).map_err(|reason| type_error(span, reason))?;
                // Reserved nominal identity, identical across GCC builtin uses
                // but disjoint from user-written structure declarations.
                if let CType::Struct { identity, .. } = &mut tag {
                    *identity = u64::MAX;
                }
                CType::Array(Box::new(tag), Some(1))
            }
            Type::Void => CType::Void,
            Type::Bool => CType::Integer { rank: IntRank::Bool, unsigned: true },
            Type::Char => CType::Integer { rank: IntRank::Char, unsigned: !self.target.char_is_signed },
            Type::Short => CType::Integer { rank: IntRank::Short, unsigned: false },
            Type::Floating(rank) => CType::Floating(*rank),
            Type::Int => CType::int(),
            Type::Long => CType::Integer { rank: IntRank::Long, unsigned: false },
            Type::LongLong => CType::Integer { rank: IntRank::LongLong, unsigned: false },
            Type::Signed(inner) => match self.resolve(inner, span)? {
                CType::Integer { rank, .. } => CType::Integer { rank, unsigned: false },
                _ => return Err(type_error(span, "signed requires an integer type")),
            },
            Type::Unsigned(inner) => match self.resolve(inner, span)? {
                CType::Integer { rank, .. } => CType::Integer { rank, unsigned: true },
                _ => return Err(type_error(span, "unsigned requires an integer type")),
            },
            Type::Alias(name) => {
                let symbol = self.lookup(name).ok_or_else(|| Diagnostic::coded(span, DiagnosticCode::SemanticUnknownTypedef, format!("unknown typedef '{name}'")))?;
                self.check_recovery_binding(symbol, span)?;
                if symbol.kind != SymbolKind::Typedef {
                    return Err(type_error(span, format!("'{name}' does not name a type")));
                }
                symbol.ty.clone()
            }
            Type::Enum { tag, enumerators } => {
                let kind = TagKind::Enum;
                let identity = if let Some(name) = tag {
                    let current = self.tags.borrow().last().expect("tag scope")
                        .get(name).cloned();
                    if let Some(entry) = current {
                        if entry.kind != kind {
                            return Err(type_error(span, format!("conflicting tag kind for '{name}'")));
                        }
                        if entry.complete.is_some() {
                            return Err(type_error(span, format!("redefinition of aggregate tag '{name}'")));
                        }
                        entry.identity
                    } else {
                        let identity = self.new_tag_identity();
                        self.insert_tag_entry(name.clone(), TagEntry { kind, identity, complete: None });
                        identity
                    }
                } else { self.new_tag_identity() };
                let bits = self.target.bits(IntRank::Int);
                let bound = 1i128 << (bits - 1);
                let mut next = 0i128;
                let mut min = i128::MAX;
                let mut max = i128::MIN;
                for (name, expr) in enumerators {
                    let value = if let Some(expr) = expr {
                        let typed = self.check_expr(expr, span)?.rvalue();
                        if !typed.ty.is_integer() {
                            return Err(type_error(span, "enumerator requires an integer constant expression"));
                        }
                        const_eval::evaluate(&typed, self.target)
                            .map_err(|e| type_error(span, format!("enumerator requires an integer constant expression: {e}")))?
                    } else { next };
                    let ty = if (-bound..bound).contains(&value) {
                        CType::int()
                    } else {
                        self.target.enum_integer(value, value)
                            .ok_or_else(|| type_error(span, "enumerator value out of range"))?
                    };
                    min = min.min(value);
                    max = max.max(value);
                    next = value + 1;
                    self.define_enumerator(name, value, ty, span)?;
                }
                let enum_ty = self.target.enum_integer(min, max)
                    .ok_or_else(|| type_error(span, "enum range has no compatible integer type"))?;
                if let Some(name) = tag {
                    self.insert_tag_entry(name.clone(), TagEntry {
                        kind, identity, complete: Some(enum_ty.clone()),
                    });
                }
                if tag.is_some() {
                    self.insert_tag_definition(identity, enum_ty.clone());
                }
                enum_ty
            }
            Type::TagRef(kind, name) => {
                let reference = self.reference_tag(*kind, name, span)?;
                if *kind == TagKind::Enum {
                    self.try_complete_tag_type(reference)?
                } else { reference }
            },
            Type::Struct { .. } | Type::Union { .. } | Type::AggregateAligned(..) =>
                self.resolve_aggregate(ty, span, false)?,
            // Outside a member declaration the wrapper describes a GNU
            // declarator alignment. An exact natural alignment changes
            // neither an object layout nor a typedef's effective alignment.
            // Do not erase a request for a different alignment: it needs
            // explicit type and backend storage representation.
            Type::MemberAligned(base, alignment) => {
                let resolved = self.resolve(base, span)?;
                let resolved = self.try_complete_tag_type(resolved)?;
                let requested = self.requested_alignment(alignment, span)?;
                let natural = resolved.align_bytes(self.target).ok_or_else(||
                    type_error(span, "aligned declarator requires complete layout"))?;
                if !resolved.is_object() || requested != natural {
                    return Err(type_error(span, "non-natural declarator alignment requires backend layout support"));
                }
                resolved
            }
            Type::BitField(..) => return Err(type_error(span,
                "bit-field declaration is only valid inside a struct or union")),
            Type::Pointer(inner) => CType::Pointer(Box::new(self.resolve(inner, span)?)),
            Type::UnprototypedFunction { result } => {
                let result = self.resolve(result, span)?;
                if matches!(result.unqualified(), CType::Array(..) | CType::Function { .. }
                    | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    return Err(type_error(span, "invalid function result type"));
                }
                CType::UnprototypedFunction { result: Box::new(result) }
            }
            Type::Function { result, params } | Type::VariadicFunction { result, params } => {
                let result = self.resolve(result, span)?;
                if matches!(result.unqualified(), CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    return Err(type_error(span, "function cannot return a function"));
                }
                if matches!(result.unqualified(), CType::Array(..)) {
                    return Err(type_error(span, "function cannot return an array"));
                }
                self.tags.borrow_mut().push(HashMap::new());
                let converted = (|| -> Result<Vec<CType>, Diagnostic> {
                    let mut converted = Vec::with_capacity(params.len());
                    for param in params {
                        let resolved = self.resolve(param, span)?;
                        let ty = self.adjust_parameter(resolved);
                        if ty.is_variably_modified() {
                            return Err(type_error(span, "variably modified function parameter types require parameter scope resolution"));
                        }
                        if !ty.is_object() {
                            return Err(type_error(span, "parameter requires a complete non-void object type"));
                        }
                        converted.push(ty);
                    }
                    Ok(converted)
                })();
                self.pop_tag_scope();
                let converted = converted?;
                if matches!(ty, Type::VariadicFunction { .. }) {
                    CType::VariadicFunction { result: Box::new(result), params: converted }
                } else {
                    CType::Function { result: Box::new(result), params: converted }
                }
            }
            Type::Array(element, bound) => {
                let element = self.resolve(element, span)?;
                let element = self.try_complete_tag_type(element)?;
                if element.has_flexible_array_member() {
                    return Err(type_error(span, "array element cannot contain a flexible array member"));
                }
                if !element.is_object() || (element.size_bytes(self.target).is_none() && !element.is_variable_array()) {
                    return Err(type_error(span, "array element requires a complete object type"));
                }
                if let Some(expr) = bound.as_deref() {
                    let typed = self.check_expr(expr, span)?.rvalue();
                    if !typed.ty.is_integer() {
                        return Err(type_error(span, "array bound requires an integer expression"));
                    }
                    match const_eval::evaluate(&typed, self.target) {
                        Ok(value) => {
                            let count = self.checked_constant_array_bound(value, expr, span)?;
                            self.checked_array_extent(&element, count, span)?;
                            CType::Array(Box::new(element), Some(count))
                        }
                        Err("not an integer constant expression") if self.capturing_vla_bounds.is_some() => {
                            let id = self.next_vla_bound;
                            self.next_vla_bound += 1;
                            let count = self.convert(typed, &self.size_type());
                            self.capturing_vla_bounds.as_mut().expect("bound capture").push((id, count));
                            CType::VariableArray(Box::new(element), id)
                        }
                        Err(reason) => return Err(type_error(span, format!(
                            "array bound requires an integer constant expression: {reason}"))),
                    }
                } else { CType::Array(Box::new(element), None) }
            },
        })
    }

    fn size_type(&self) -> CType {
        CType::Integer { rank: IntRank::Long, unsigned: true }
    }

    fn checked_object_size(&self, size: u64, span: Span) -> Result<u64, Diagnostic> {
        if size > self.target.max_size_bytes() {
            return Err(type_error(span, "object size exceeds target size limit"));
        }
        Ok(size)
    }

    fn checked_array_extent(&self, element: &CType, count: u64, span: Span)
        -> Result<(), Diagnostic>
    {
        let Some(element_size) = element.size_bytes(self.target) else { return Ok(()); };
        let size = element_size.checked_mul(count)
            .ok_or_else(|| type_error(span, "array size exceeds the supported range"))?;
        self.checked_object_size(size, span)?;
        Ok(())
    }

    /// Resolve a local declarator and take ownership of its bound evaluations.
    /// Each occurrence gets a new ID even when the source expressions match.
    fn resolve_local_type(&mut self, ty: &Type, span: Span) -> Result<(CType, RuntimeBounds), Diagnostic> {
        debug_assert!(self.capturing_vla_bounds.is_none());
        self.capturing_vla_bounds = Some(Vec::new());
        let resolved = self.resolve(ty, span);
        let bounds = self.capturing_vla_bounds.take().expect("local capture");
        Ok((resolved?, bounds.into_boxed_slice()))
    }

    fn object_size_expression(&self, ty: &CType, span: Span) -> Result<CheckedExpr, Diagnostic> {
        let size_ty = self.size_type();
        if let Some(size) = ty.size_bytes(self.target) {
            let size = self.checked_object_size(size, span)?;
            return Ok(CheckedExpr::value(size_ty, CheckedExprKind::Literal(size)));
        }
        let (element, count) = match ty.unqualified() {
            CType::VariableArray(element, id) => {
                let lvalue = CheckedExpr { ty: size_ty.clone(), category: Category::LValue,
                    kind: CheckedExprKind::Name(vla_bound_name(*id)), source_span:None };
                (element, lvalue.rvalue())
            }
            CType::Array(element, Some(count)) => {
                let count = self.checked_object_size(*count, span)?;
                if let Some(element_size) = element.size_bytes(self.target) {
                    let size = element_size.checked_mul(count).ok_or_else(||
                        type_error(span, "array size exceeds the supported range"))?;
                    let size = self.checked_object_size(size, span)?;
                    return Ok(CheckedExpr::value(size_ty, CheckedExprKind::Literal(size)));
                }
                (element, CheckedExpr::value(size_ty.clone(), CheckedExprKind::Literal(count)))
            }
            _ => return Err(type_error(span, "sizeof requires a complete object type (not void or function)")),
        };
        let size = self.object_size_expression(element, span)?;
        Ok(CheckedExpr::value(size_ty, CheckedExprKind::Binary(BinOp::Mul, Box::new(count), Box::new(size))))
    }

    /// C adjusts array and function parameter declarations to pointers.
    /// Do this at both prototype resolution and definition checking.
    fn adjust_parameter(&self, ty: CType) -> CType {
        match ty {
            CType::Array(element, _) | CType::VariableArray(element, _) => CType::Pointer(element),
            CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. } => CType::Pointer(Box::new(ty)),
            other => other,
        }
    }

    fn define_local(&mut self, name: &str, ty: CType, kind: SymbolKind, linkage: Linkage, is_register: bool, span: Span) -> Result<(), Diagnostic> {
        let scope = self.locals.last().expect("local declaration outside a function");
        if scope.contains_key(name) {
            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticDuplicateDeclaration, format!("duplicate declaration of '{name}'")));
        }
        // Only a genuinely outer binding counts: the current scope is
        // checked above, and sibling scopes are not visible. Skip the
        // enclosing-scope walk entirely unless -Wshadow is requested.
        if self.warning_policy.enabled("shadow") {
            #[cfg(test)]
            let mut probes = 0;
            let local_shadow = self.locals.iter().rev().skip(1).any(|scope| {
                #[cfg(test)]
                {
                    probes += 1;
                }
                scope.contains_key(name)
            });
            #[cfg(test)]
            self.shadow_scope_probes.set(self.shadow_scope_probes.get() + probes);
            let shadows = local_shadow || self.globals.contains_key(name);
            if shadows {
                self.emitted_warnings.push(ReportedDiagnostic::warning(
                    Diagnostic::semantic(span, format!("declaration of '{name}' shadows a previous declaration")),
                    "shadow",
                ));
            }
        }
        // GCC diagnoses unused automatic bindings even when volatile or
        // atomic stores are observable; only linked aliases are exempt here.
        let warning_exempt = linkage != Linkage::None;
        self.locals.last_mut().expect("local scope").insert(name.to_owned(), Symbol {
                recovery_invalid: false,
            ty, kind, linkage, defined: true, asm_label: None, enum_value: None, is_register, is_thread_local: false, local_name: None, old_style_signature: None, non_inline_or_extern: false, inline_declaration: None,
        });
        if kind == SymbolKind::Object {
            // Extern aliases are not automatic locals for unused diagnostics.
            // Volatile and atomic locals still participate, matching GCC.
            self.register_warning_binding(name, span, false, warning_exempt);
        }
        Ok(())
    }

    fn declare_global(
        &mut self, name: &str, ty: CType, kind: SymbolKind,
        defining: bool, storage: StorageClass, span: Span
    ) -> Result<(), Diagnostic> {
        let is_thread_local = storage.is_thread_local();
        if is_thread_local && kind != SymbolKind::Object {
            return Err(type_error(span, "thread storage requires an object declaration"));
        }
        let storage = storage.linkage_storage();
        let requested = if matches!(kind, SymbolKind::Typedef | SymbolKind::Enumerator) {
            Linkage::None
        } else if storage == StorageClass::Static {
            Linkage::Internal
        } else {
            Linkage::External
        };
        if self.rollback_log.is_some() || !self.statement_undo.is_empty() {
            // Log the first value at every active recovery checkpoint.
            // A failure in a nested statement restores just that statement,
            // while failure of the containing statement restores all of it.
            let previous = self.globals.get(name).cloned();
            if let Some(log) = &mut self.rollback_log {
                log.entry(name.to_owned()).or_insert_with(|| previous.clone());
            }
            for log in &mut self.statement_undo {
                log.entry(name.to_owned()).or_insert_with(|| previous.clone());
            }
        }
        if let Some(prior) = self.globals.get_mut(name) {
            if prior.is_thread_local != is_thread_local {
                return Err(type_error(span, format!("conflicting thread storage for '{name}'")));
            }
            if let Some(abi) = &prior.old_style_signature {
                if !matches!(&ty, CType::UnprototypedFunction { .. }) && abi.composite(&ty).is_none() {
                    return Err(Diagnostic::coded(span, DiagnosticCode::SemanticConflictingDeclaration,
                        format!("conflicting declaration of '{name}'")));
                }
            }
            let Some(composite) = prior.ty.composite(&ty).filter(|_| prior.kind == kind) else {
                return Err(Diagnostic::coded(span, DiagnosticCode::SemanticConflictingDeclaration, format!("conflicting declaration of '{name}'")));
            };
            // An extern redeclaration inherits a previous internal linkage.
            // Explicit static cannot follow a prior external declaration.
            if prior.linkage != requested && storage != StorageClass::Extern
                && !(kind == SymbolKind::Function && storage == StorageClass::Default) {
                return Err(type_error(span, format!("conflicting linkage for '{name}'")));
            }
            if defining && prior.defined {
                return Err(Diagnostic::coded(span, DiagnosticCode::SemanticMultipleDefinitions, format!("multiple definitions of '{name}'")));
            }
            prior.ty = composite;
            prior.defined |= defining;
        } else {
            self.globals.insert(name.to_owned(), Symbol {
                recovery_invalid: false,
                ty, kind, linkage: requested, defined: defining, asm_label: None, enum_value: None, is_register: false, is_thread_local, local_name: None, old_style_signature: None, non_inline_or_extern: false, inline_declaration: None,
            });
        }
        Ok(())
    }

    fn restore_symbols(&mut self, changed: HashMap<String, Option<Symbol>>) {
        for (name, previous) in changed {
            match previous {
                Some(symbol) => { self.globals.insert(name, symbol); }
                None => { self.globals.remove(&name); }
            }
        }
    }

    /// Diagnostic-only entry point. Independent top-level statements inside
    /// each function body can produce separate errors, while the failed
    /// function is never committed to the persistent symbol table.
    /// A successful function still commits normally.
    pub fn check_item_diagnostics(
        &mut self, item: ExternalItem, max_errors: usize
    ) -> Vec<Diagnostic> {
        self.check_item_diagnostics_impl(item, max_errors, false).1
    }

    fn check_item_diagnostics_impl(
        &mut self, item: ExternalItem, max_errors: usize, damaged: bool,
    ) -> (bool, Vec<Diagnostic>) {
        if max_errors == 0 { return (false, Vec::new()); }
        assert!(self.rollback_log.is_none() && self.recovery_errors.is_none(),
            "nested semantic diagnostic recovery is unsupported");
        self.begin_tag_transaction();
        self.rollback_log = Some(HashMap::new());
        self.recovery_errors = Some(Vec::new());
        self.recovery_limit = max_errors;
        self.recovery_damaged_item = damaged;
        self.recovery_item_invalid = false;
        let binding = match &item {
            ExternalItem::Declaration(decl) => Some((decl.name.clone(), SymbolKind::Object)),
            ExternalItem::Typedef(decl) => Some((decl.name.clone(), SymbolKind::Typedef)),
            ExternalItem::Function(func) => Some((func.name.clone(), SymbolKind::Function)),
            ExternalItem::Tag(..) | ExternalItem::StaticAssert(_) => None,
        };
        // Attribute metadata is stored separately from global symbols; a
        // partially checked function can publish it before being rejected.
        let prior_attributes = binding.as_ref()
            .and_then(|(name, _)| self.symbol_attributes.get(name).copied());
        let result = self.check_item(item);
        self.recovery_damaged_item = false;
        let dependent = self.recovery_dependency.replace(false);
        let invalid = std::mem::take(&mut self.recovery_item_invalid);
        let mut errors = self.recovery_errors.take().expect("diagnostic collection");
        if let Err(error) = result {
            if !dependent && errors.len() < max_errors { errors.push(error); }
        }
        let changed = self.rollback_log.take().expect("symbol transaction");
        let accepted = !(damaged || dependent || invalid || !errors.is_empty());
        self.finish_tag_transaction(!accepted);
        if !accepted {
            self.restore_symbols(changed);
            if let Some((name, kind)) = binding {
                match prior_attributes {
                    Some(attrs) => { self.symbol_attributes.insert(name.clone(), attrs); }
                    None => { self.symbol_attributes.remove(&name); }
                }
                if !self.globals.contains_key(&name) {
                    self.recovery_invalid_globals.insert(name, Self::invalid_recovery_symbol(kind));
                }
            }
        } else if let Some((name, _)) = binding {
            self.recovery_invalid_globals.remove(&name);
        }
        debug_assert!(self.statement_undo.is_empty());
        self.statement_undo.clear();
        self.recovery_limit = 0;
        (accepted, errors)
    }

    /// Check an external item transactionally, rolling back only the globals
    /// and tags touched on failure. The normal fail-fast entry point stays
    /// allocation free beyond the compilation's necessary symbol table operations.
    pub fn check_item_recovering(
        &mut self, item: ExternalItem
    ) -> Result<CheckedItem, Diagnostic> {
        assert!(self.rollback_log.is_none(), "nested semantic transactions are unsupported");
        self.begin_tag_transaction();
        self.rollback_log = Some(HashMap::new());
        let result = self.check_item(item);
        let changed = self.rollback_log.take().expect("transaction log");
        self.finish_tag_transaction(result.is_err());
        if result.is_err() {
            for (name, previous) in changed {
                match previous {
                    Some(symbol) => { self.globals.insert(name, symbol); }
                    None => { self.globals.remove(&name); }
                }
            }
        }
        result
    }

    /// Check one top-level item and discard warnings emitted by a failed item.
    /// A rejected declaration must not leave misleading diagnostics in the
    /// stream consumed by subsequent successful items.
    pub fn check_item(&mut self, item: ExternalItem) -> Result<CheckedItem, Diagnostic> {
        let previous = self.emitted_warnings.len();
        let previous_conversions = self.conversion_warnings.borrow().len();
        let result = self.check_item_impl(item).and_then(|checked| {
            // No additional tree traversal on units without atomic aggregates.
            // Type-only declarations and unused prototypes may introduce the
            // checked type. Do not send unsupported storage/effects to either backend.
            if self.saw_atomic_aggregate.get() {
                let declaration_only = match &checked {
                    CheckedItem::Tag | CheckedItem::Typedef { .. } => true,
                    CheckedItem::Declaration(d) => matches!(d.ty,
                        CType::Function { .. } | CType::VariadicFunction { .. } |
                        CType::UnprototypedFunction { .. }),
                    _ => false,
                };
                if !declaration_only &&
                    checked.contains_memory_qualifier(CType::contains_atomic_aggregate)
                {
                    return Err(type_error(Span::default(),
                        "atomic aggregate storage or executable use requires backend support"));
                }
            }
            Ok(checked)
        });
        if result.is_err() {
            self.emitted_warnings.truncate(previous);
            self.conversion_warnings.get_mut().truncate(previous_conversions);
        }
        result
    }

    /// Final checked declaration metadata, including annotations on later redeclarations.
    pub fn symbol_attributes(&self, name: &str) -> SymbolAttributes {
        self.symbol_attributes.get(name).copied().unwrap_or_default()
    }

    /// Query the checked declaration promise for a resolved direct function
    /// designator, after successful item/translation-unit checking. Do not
    /// infer this fact from a pointer-valued object, even if its source name
    /// shadows a file-scope noreturn function. Indirect calls remain unknown.
    pub fn direct_callee_noreturn(&self, callee: &CheckedExpr) -> bool {
        if callee.category != Category::Function {
            return false;
        }
        match &callee.kind {
            CheckedExprKind::Name(name) => runtime_builtin_callee(name).is_some()
                || self.symbol_attributes(name).noreturn,
            _ => false,
        }
    }

    fn merged_symbol_attributes(&self, name: &str, attrs: SymbolAttributes, function: bool, span: Span) -> Result<SymbolAttributes, Diagnostic> {
        if attrs.noreturn && !function { return Err(type_error(span, "noreturn requires a function declaration")); }
        if attrs.comdat && !function { return Err(type_error(span, "compiler_comdat requires a file-scope function")); }
        self.symbol_attributes(name).merge(attrs).map_err(|message| type_error(span, message))
    }

    fn check_item_impl(&mut self, item: ExternalItem) -> Result<CheckedItem, Diagnostic> {
        match item {
            ExternalItem::Tag(ty, span) => {
                self.declare_tag_only(&ty, span)?;
                Ok(CheckedItem::Tag)
            }
            ExternalItem::StaticAssert(assertion) => {
                self.check_static_assert(&assertion)?;
                Ok(CheckedItem::Tag)
            }
            ExternalItem::Typedef(decl) => {
                let mut unsupported = decl.symbol_attributes;
                unsupported.unused = false;
                if unsupported != SymbolAttributes::default() { return Err(type_error(decl.span, "symbol attribute requires a non-typedef declaration")); }
                if decl.implicit_int {
                    self.warn_implicit_int(decl.name_span.unwrap_or(decl.span), &decl.name, false);
                }
                let ty = self.resolve(&decl.ty, decl.span)?;
                self.declare_global(&decl.name, ty.clone(), SymbolKind::Typedef, false, decl.storage,
                    decl.name_span.unwrap_or(decl.span))?;
                Ok(CheckedItem::Typedef { name: decl.name, ty })
            }
            ExternalItem::Declaration(decl) => self.check_global(decl).map(CheckedItem::Declaration),
            ExternalItem::Function(func) => self.check_function(func).map(CheckedItem::Function),
        }
    }

    /// A narrow string initializes a character array, not a scalar pointer.
    /// For an incomplete array the NUL is included in the inferred bound;
    /// an explicitly sized array may omit the final NUL, as required by C.
    fn complete_string_array(
        &mut self, ty: CType, initializer: Option<&Expr>, span: Span
    ) -> Result<CType, Diagnostic> {
        if let (CType::Array(element, bound), Some(Expr::StringLiteral(bytes))) =
            (&ty, initializer.map(Expr::without_location)) {
            if matches!(element.unqualified(), CType::Integer { rank: IntRank::Char, .. }) {
                let len = u64::try_from(bytes.len())
                    .map_err(|_| type_error(span, "string literal exceeds supported array size"))?;
                if bound.as_ref().is_some_and(|&count| count < len.saturating_sub(1)) {
                    return Err(type_error(span, "string literal is too long for character array"));
                }
                if bound.is_none() {
                    self.checked_array_extent(element, len, span)?;
                    return Ok(CType::Array(element.clone(), Some(len)));
                }
            }
        }
        if let (CType::Array(element, None), Some(Expr::Initializer(values))) =
            (&ty, initializer.map(Expr::without_location)) {
            let element = element.as_ref().clone();
            let bound = self.infer_incomplete_array_bound(&element, values, span)?;
            self.checked_array_extent(&element, bound, span)?;
            return Ok(CType::Array(Box::new(element), Some(bound)));
        }
        Ok(ty)
    }

    /// Evaluate a C99 designator index as an integer constant expression.
    /// Negative indices and enormous sparse arrays are diagnosed before
    /// converting to host indexes or allocating initializer vectors.
    fn initializer_index(&mut self, expr: &Expr, span: Span) -> Result<u64, Diagnostic> {
        let typed = self.check_expr(expr, expr.location().unwrap_or(span))?;
        if !typed.ty.is_integer() {
            return Err(type_error(span, "array designator requires integer constant expression"));
        }
        let value = const_eval::evaluate(&typed, self.target)
            .map_err(|_| type_error(span, "array designator requires integer constant expression"))?;
        if value < 0 {
            return Err(type_error(span, "array designator index must be non-negative"));
        }
        u64::try_from(value)
            .map_err(|_| type_error(span, "array designator index exceeds the supported range"))
    }

    /// Resolve one C99 designator path through the current aggregate, with
    /// strict bounds and member-name constraints at *every* level.
    fn initializer_path(
        &mut self, ty: &CType, path: &[Designator], span: Span,
    ) -> Result<(Vec<usize>, CType), Diagnostic> {
        let mut current = ty;
        let mut slots = Vec::with_capacity(path.len());
        for part in path {
            let (index, next) = match (part, current.unqualified()) {
                (Designator::Field(name), CType::Struct { identity, members, .. } |
                    CType::Union { identity, members, .. }) => {
                    let i = self.aggregate_member_slot(*identity, members, name.as_str())
                        .ok_or_else(|| type_error(span,
                            format!("unknown initializer member '{name}'")))?;
                    (i, &members[i].ty)
                }
                (Designator::Index(expr), CType::Array(element, bound)) => {
                    let i = self.initializer_index(expr, span)?;
                    if bound.is_some_and(|count| i >= count) {
                        return Err(type_error(span, "array designator index exceeds bound"));
                    }
                    (usize::try_from(i).map_err(|_| type_error(
                        span, "array designator index too large"))?, element.as_ref())
                }
                (Designator::Field(_), _) => return Err(type_error(span,
                    "field designator requires struct or union initializer")),
                (Designator::Index(_), _) => return Err(type_error(span,
                    "array designator requires array initializer")),
            };
            slots.push(index);
            current = next;
        }
        Ok((slots, current.clone()))
    }

    /// Resolve the selected subobject type for an initializer path.
    fn initializer_subobject_type(
        ty: &CType, path: &[usize], span: Span,
    ) -> Result<CType, Diagnostic> {
        let mut current = ty;
        for &slot in path {
            current = match current.unqualified() {
                CType::Struct { members, .. } | CType::Union { members, .. } =>
                    &members.get(slot).ok_or_else(|| type_error(span,
                        "too many struct or union initializers"))?.ty,
                CType::Array(element, Some(count)) => {
                    if u64::try_from(slot).map_or(true, |i| i >= *count) {
                        return Err(type_error(span, "too many array initializers"));
                    }
                    element.as_ref()
                }
                CType::Array(element, None) => element.as_ref(),
                _ => return Err(type_error(span,
                    "initializer designator requires aggregate subobject")),
            };
        }
        Ok(current.clone())
    }

    /// Best-effort read-only expression type for deciding whether a brace-elided
    /// initializer targets an aggregate as a whole or descends to a leaf.
    fn initializer_peek_expression_type(&self, expr: &Expr) -> Option<CType> {
        match expr.without_location() {
            Expr::Name(name) => {
                let symbol = self.lookup(name)?;
                (symbol.kind != SymbolKind::Typedef).then(|| symbol.ty.clone())
            }
            Expr::Member(base, field, arrow) => {
                let base_ty = self.initializer_peek_expression_type(base)?;
                let object_ty = if *arrow {
                    let CType::Pointer(inner) = base_ty.unqualified() else { return None };
                    inner.as_ref().clone()
                } else { base_ty };
                let complete = self.try_complete_tag_type(object_ty).ok()?;
                let (identity, members) = match complete.unqualified() {
                    CType::Struct { identity, members, .. }
                    | CType::Union { identity, members, .. } => (*identity, members),
                    _ => return None,
                };
                let slot = self.aggregate_member_slot(identity, members, field.as_str())?;
                Some(members[slot].ty.clone())
            }
            Expr::Index(base, offset) => {
                for operand in [base.as_ref(), offset.as_ref()] {
                    let Some(ty) = self.initializer_peek_expression_type(operand) else { continue };
                    match ty.unqualified() {
                        CType::Array(element, _) | CType::VariableArray(element, _) =>
                            return Some(element.as_ref().clone()),
                        CType::Pointer(element) => return Some(element.as_ref().clone()),
                        _ => {}
                    }
                }
                None
            }
            Expr::Unary(UnOp::Deref, inner) => {
                let ty = self.initializer_peek_expression_type(inner)?;
                let CType::Pointer(pointee) = ty.unqualified() else { return None };
                Some(pointee.as_ref().clone())
            }
            Expr::Unary(UnOp::Address, inner) =>
                self.initializer_peek_expression_type(inner)
                    .map(|ty| CType::Pointer(Box::new(ty))),
            Expr::Call(callee, _) => {
                let callee_ty = self.initializer_peek_expression_type(callee)?;
                let result_type = match callee_ty.unqualified() {
                    CType::Function { result, .. } |
                    CType::VariadicFunction { result, .. } |
                    CType::UnprototypedFunction { result } => result.as_ref(),
                    CType::Pointer(inner) => match inner.unqualified() {
                        CType::Function { result, .. } |
                        CType::VariadicFunction { result, .. } |
                        CType::UnprototypedFunction { result } => result.as_ref(),
                        _ => return None,
                    },
                    _ => return None,
                };
                Some(result_type.clone())
            }
            Expr::Assign(lhs, _) => self.initializer_peek_expression_type(lhs),
            Expr::Comma(_, rhs) => self.initializer_peek_expression_type(rhs),
            Expr::Conditional(_, yes, no) => {
                let yes_ty = self.initializer_peek_expression_type(yes)?;
                let no_ty = self.initializer_peek_expression_type(no)?;
                yes_ty.unqualified().same_type(no_ty.unqualified()).then_some(yes_ty)
            }
            Expr::CompoundLiteral(type_name, _) => self.initializer_peek_type_name(type_name),
            Expr::StatementExpression(statements) => match statements.last()? {
                Stmt::Expr(Some(expression)) =>
                    self.initializer_peek_expression_type(expression),
                _ => None,
            },
            _ => None,
        }
    }

    /// Resolve a compound-literal type-name read-only for bound inference;
    /// inline definitions stay deferred to the real initializer check.
    fn initializer_peek_type_name(&self, ty: &Type) -> Option<CType> {
        match ty {
            Type::DeclarationGroup { ty, .. } => self.initializer_peek_type_name(ty),
            Type::Qualified(inner, _) => self.initializer_peek_type_name(inner),
            Type::Alias(name) => {
                let symbol = self.lookup(name)?;
                (symbol.kind == SymbolKind::Typedef).then(|| symbol.ty.clone())
            }
            Type::TagRef(kind, name) => {
                let identity = self.lookup_tag(*kind, name, Span::default()).ok()??;
                self.try_complete_tag_type(CType::TagRef {
                    kind: *kind, name: name.clone(), identity,
                }).ok()
            }
            _ => None,
        }
    }

    /// Whether a non-braced initializer consumes the selected aggregate as a
    /// whole (a compatible record value or a character-array string literal)
    /// rather than descending through brace elision to its first leaf.
    fn initializer_initializes_aggregate_whole(
        &self, initializer: &Expr, current: &CType,
    ) -> bool {
        match current.unqualified() {
            CType::Struct { .. } | CType::Union { .. } =>
                self.initializer_peek_expression_type(initializer)
                    .is_some_and(|candidate| candidate.unqualified()
                        .same_type(current.unqualified())),
            CType::Array(element, Some(_)) =>
                matches!(initializer.without_location(), Expr::StringLiteral(_))
                    && matches!(element.unqualified(),
                        CType::Integer { rank: IntRank::Char, .. }),
            _ => false,
        }
    }

    /// Deduce an incomplete outer array's bound from the same leaf cursor
    /// used by the deep initializer checker. Braces elide through nested
    /// arrays/structs and nested designations update the current subobject.
    fn infer_incomplete_array_bound(
        &mut self, element: &CType, values: &[Expr], span: Span,
    ) -> Result<u64, Diagnostic> {
        let outer = CType::Array(Box::new(element.clone()), None);
        let mut next_path: Option<Vec<usize>> = Some(vec![0]);
        let mut highest: Option<usize> = None;
        for value in values {
            let located = value.location().unwrap_or(span);
            let (mut path, initializer) = match value.without_location() {
                Expr::Designated { path, value } => {
                    let (slots, _) = self.initializer_path(&outer, path, located)?;
                    (slots, value.as_ref())
                }
                _ => {
                    let path = next_path.clone().ok_or_else(|| type_error(
                        located, "too many positional initializers after nested designator"))?;
                    (path, value)
                }
            };
            if path.is_empty() {
                return Err(type_error(located, "empty initializer designation"));
            }
            let mut current = Self::initializer_subobject_type(&outer, &path, located)?;
            while !matches!(initializer.without_location(), Expr::Initializer(_))
                && !self.initializer_initializes_aggregate_whole(initializer, &current)
            {
                let first = match current.unqualified() {
                    CType::Struct { members, .. } | CType::Union { members, .. } =>
                        members.first().map(|member| member.ty.clone()),
                    CType::Array(element, Some(bound)) if *bound > 0 =>
                        Some(element.as_ref().clone()),
                    _ => None,
                };
                let Some(first) = first else { break };
                path.push(0);
                current = first;
            }
            highest = Some(highest.map_or(path[0], |highest| highest.max(path[0])));
            next_path = Self::initializer_next_subobject(&outer, &path);
        }
        match highest {
            None => Ok(0),
            Some(index) => u64::try_from(index).ok()
                .and_then(|index| index.checked_add(1))
                .ok_or_else(|| type_error(span, "array initializer bound overflow")),
        }
    }

    /// Expand a *braced* checked aggregate initializer into explicit
    /// leaf writes, with source-order subobject paths. Omitted members are
    /// intentionally absent: the enclosing object is zero-filled once by
    /// either static ELF or stack lowering, and a later parent replacement
    /// must discard all earlier children, including omitted ones.
    ///
    /// Non-braced aggregate values (such as a struct copied from a variable)
    /// remain whole-subobject writes; a later child designator can update
    /// part of that stored value without losing its other members.
    fn initializer_explicit_leaves(
        prefix: Vec<usize>, checked: CheckedExpr,
        out: &mut Vec<(Vec<usize>, CheckedExpr)>,
    ) {
        let CheckedExpr { ty, category, kind, source_span } = checked;
        match kind {
            CheckedExprKind::Initializer(values) => {
                for (index, value) in values.into_iter().enumerate() {
                    let mut path = prefix.clone();
                    path.push(index);
                    Self::initializer_explicit_leaves(path, value, out);
                }
            }
            CheckedExprKind::SparseInitializer(entries) => {
                for (index, value) in entries {
                    let mut path = prefix.clone();
                    path.push(index);
                    Self::initializer_explicit_leaves(path, value, out);
                }
            }
            CheckedExprKind::DeepInitializer(entries) => {
                for (suffix, value) in entries {
                    let mut path = prefix.clone();
                    path.extend(suffix);
                    Self::initializer_explicit_leaves(path, value, out);
                }
            }
            other => out.push((prefix, CheckedExpr { ty, category, kind: other, source_span })),
        }
    }

    /// C99 6.7.8: after a designated (or positional) initializer, the
    /// next undesignated expression initializes the following subobject.
    /// Walk outwards from the current path to find its next struct member
    /// or array element. In a union, an initializer cannot move to a
    /// different member positionally; only an explicit designator may
    /// select another union arm.
    fn initializer_next_subobject(ty: &CType, path: &[usize]) -> Option<Vec<usize>> {
        let mut parents = Vec::with_capacity(path.len());
        let mut current = ty;
        for &index in path {
            parents.push(current);
            current = match current.unqualified() {
                CType::Struct { members, .. } | CType::Union { members, .. } =>
                    &members.get(index)?.ty,
                CType::Array(element, Some(bound))
                    if u64::try_from(index).ok()? < *bound => element.as_ref(),
                CType::Array(element, None) => element.as_ref(),
                _ => return None,
            };
        }
        for depth in (0..path.len()).rev() {
            let next = path[depth].checked_add(1)?;
            let valid = match parents[depth].unqualified() {
                CType::Struct { members, .. } => next < members.len(),
                CType::Array(_, Some(bound)) =>
                    u64::try_from(next).is_ok_and(|index| index < *bound),
                CType::Array(_, None) => true,
                // C has one active union member, not a positional list.
                CType::Union { .. } => false,
                _ => false,
            };
            if valid {
                let mut successor = path[..depth].to_vec();
                successor.push(next);
                return Some(successor);
            }
        }
        None
    }

    /// Use flat source-order paths for nested designations so two writes like
    /// `[1].a=3,[1].b=4` do not each reset the other's struct storage.
    /// The current-object cursor tracks the next nested subobject across
    /// aggregate boundaries, not merely the next top-level member.
    fn check_deep_initializer(
        &mut self, values: &[Expr], ty: &CType, span: Span, is_static: bool,
    ) -> Result<CheckedExpr, Diagnostic> {
        let any_designated = values.iter().any(|value| matches!(
            value.without_location(), Expr::Designated { .. }
        ));
        let mut indexed = any_designated.then(InitializerPathIndex::new);
        let mut checked_paths: Vec<(Vec<usize>, CheckedExpr)> = Vec::new();
        // None means the initializer exhausted the enclosing object.
        // A later explicit designator may still select any valid path.
        let mut next_path: Option<Vec<usize>> = Some(vec![0]);
        for value in values {
            let located = value.location().unwrap_or(span);
            let (mut path, initializer) = match value.without_location() {
                Expr::Designated { path, value } => {
                    let (slots, _) = self.initializer_path(ty, path, located)?;
                    (slots, value.as_ref())
                }
                _ => {
                    let path = next_path.clone().ok_or_else(|| type_error(
                        located, "too many positional initializers after nested designator"))?;
                    (path, value)
                }
            };
            if path.is_empty() {
                return Err(type_error(located, "empty initializer designation"));
            }
            // Resolve positional elements with the same aggregate checks.
            let mut current = ty;
            for &slot in &path {
                current = match current.unqualified() {
                    CType::Struct { members, .. } | CType::Union { members, .. } =>
                        &members.get(slot).ok_or_else(|| type_error(located,
                            "too many struct or union initializers"))?.ty,
                    CType::Array(element, Some(count)) => {
                        if u64::try_from(slot).map_or(true, |i| i >= *count) {
                            return Err(type_error(located, "too many array initializers"));
                        }
                        element.as_ref()
                    }
                    _ => return Err(type_error(located,
                        "initializer designator requires aggregate subobject")),
                };
            }
            // C99 6.7.8 brace elision: a non-braced scalar initializer for
            // a selected aggregate initializes its first nested subobject.
            // Try normal aggregate assignment first: compatible struct
            // copies, string-initialized character arrays and braced
            // initializers must keep the selected parent as their target.
            // Both positional and one-component designated aggregate
            // initializers may elide braces (e.g. {.a=3,4} for int a[2]).
            let mut checked = self.check_object_initializer(
                initializer, current, span, is_static);
            while checked.is_err()
                && !matches!(initializer.without_location(), Expr::Initializer(_))
            {
                let first = match current.unqualified() {
                    CType::Struct { members, .. } | CType::Union { members, .. } =>
                        members.first().map(|member| &member.ty),
                    CType::Array(element, Some(bound)) if *bound > 0 =>
                        Some(element.as_ref()),
                    _ => None,
                };
                let Some(first) = first else { break };
                path.push(0);
                current = first;
                checked = self.check_object_initializer(
                    initializer, current, span, is_static);
            }
            let checked = checked?;
            // GCC and Clang differ if a non-braced *struct copy* is
            // followed by a nested child initializer: GCC can discard
            // that whole earlier copy, while Clang retains its siblings.
            // Braced parents are normalized to explicit leaves below;
            // non-braced aggregate copies remain fail-closed in this case.
            if let Some(index) = indexed.as_mut() {
                if index.prefix_has_non_string_aggregate(&path) {
                    return Err(type_error(located,
                        "partial override of non-braced aggregate initializer is unsupported"));
                }
                // A later initializer of an entire parent replaces all earlier
                // children, including those omitted by its braces. Selecting a
                // different union arm also replaces all prior writes to that
                // union. Earlier whole-object values are kept when a later
                // designator modifies only one child of the same object.
                index.remove_overridden(ty, &path);
                let mut leaves = Vec::new();
                Self::initializer_explicit_leaves(path.clone(), checked, &mut leaves);
                for (leaf_path, leaf) in leaves {
                    // A later leaf overrides exactly that earlier leaf (or a
                    // different active union member), never its siblings. The
                    // displaced expression and its side effects leave checked IR.
                    index.remove_leaf_overrides(ty, &leaf_path);
                    index.insert_leaf(leaf_path, leaf);
                }
            } else {
                // All-positional brace elision walks the subobject cursor
                // monotonically, so no prior path can overlap and leaves append
                // directly without any override rescan.
                let mut leaves = Vec::new();
                Self::initializer_explicit_leaves(path.clone(), checked, &mut leaves);
                checked_paths.extend(leaves);
            }
            next_path = Self::initializer_next_subobject(ty, &path);
        }
        #[cfg(test)]
        let deep_scans = indexed.as_ref().map_or(0, |index| index.scans);
        let checked_paths = match indexed {
            Some(index) => index.entries.into_iter()
                .filter_map(|(path, value)| value.map(|value| (path, value)))
                .collect(),
            None => checked_paths,
        };
        #[cfg(test)]
        self.initializer_deep_scans
            .set(self.initializer_deep_scans.get() + deep_scans);
        Ok(CheckedExpr::value(ty.clone(),
            CheckedExprKind::DeepInitializer(checked_paths)))
    }

    fn check_object_initializer(
        &mut self, original: &Expr, ty: &CType, span: Span, is_static: bool
    ) -> Result<CheckedExpr, Diagnostic> {
        let span = original.location().unwrap_or(span);
        let original = original.without_location();
        // Top-level incomplete arrays are completed before reaching this
        // checker; a remaining incomplete array is not an initializer target.
        if matches!(ty.unqualified(), CType::Array(_, None)) {
            return Err(type_error(span, "incomplete array initializer"));
        }
        // Bit-fields use the ordinary typed integer initializer checker.
        // The checked aggregate retains member indices; native automatic and
        // static object emitters pack only each selected bit range and leave
        // neighboring fields intact.
        if let Expr::Initializer(values) = original {
            let any_designated = values.iter().any(|value| matches!(
                value.without_location(), Expr::Designated { .. }
            ));
            if values.iter().any(|value| matches!(
                value.without_location(), Expr::Designated { path, .. } if path.len() > 1
            )) {
                return self.check_deep_initializer(values, ty, span, is_static);
            }
            // Every entry has a source-order position. Designators can change
            // the current object; the next undesignated entry follows that
            // element, not the previous positional index.
            let mut entries: Vec<(usize, CheckedExpr)> =
                Vec::with_capacity(values.len());
            let mut cursor = 0usize;
            let mut has_designators = false;
            let is_union_type = matches!(ty.unqualified(), CType::Union { .. });
            let mut override_slots: Option<HashMap<usize, usize>> =
                (any_designated && !is_union_type).then(HashMap::new);
            let array = matches!(ty.unqualified(), CType::Array(..));
            for value in values {
                let designated = matches!(value.without_location(), Expr::Designated { .. });
                let (slot, input) = match value.without_location() {
                    Expr::Designated { path, value: inner } => {
                        has_designators = true;
                        if path.len() != 1 {
                            return Err(type_error(value.location().unwrap_or(span),
                                "nested designator paths are not yet supported"));
                        }
                        let slot = match (&path[0], ty.unqualified()) {
                            (Designator::Index(index), CType::Array(_, _)) =>
                                usize::try_from(self.initializer_index(index, span)?)
                                    .map_err(|_| type_error(span, "array designator index too large"))?,
                            (Designator::Field(field), CType::Struct { identity, members, .. } |
                                CType::Union { identity, members, .. }) =>
                                self.aggregate_member_slot(*identity, members, field.as_str())
                                    .ok_or_else(|| type_error(span,
                                        format!("unknown initializer member '{field}'")))?,
                            (Designator::Field(_), _) => return Err(type_error(span,
                                "field designator requires struct or union initializer")),
                            (Designator::Index(_), _) => return Err(type_error(span,
                                "array designator requires array initializer")),
                        };
                        (slot, inner.as_ref())
                    }
                    _ => (cursor, value),
                };
                let element = match ty.unqualified() {
                    CType::Struct { members, .. } => members.get(slot).map(|m| &m.ty)
                        .ok_or_else(|| type_error(span, "too many struct initializers"))?,
                    CType::Union { members, .. } => members.get(slot).map(|m| &m.ty)
                        .ok_or_else(|| type_error(span, "too many union initializers"))?,
                    CType::Array(element, Some(count)) => {
                        if u64::try_from(slot).map_or(true, |i| i >= *count) {
                            return Err(type_error(span, if has_designators {
                                "array designator index exceeds bound"
                            } else { "too many array initializers" }));
                        }
                        element.as_ref()
                    }
                    CType::Array(_, None) => return Err(type_error(span,
                        "incomplete array initializer")),
                    _ => {
                        if has_designators {
                            return Err(type_error(span,
                                "designated initializer requires aggregate type"));
                        }
                        if values.len() != 1 {
                            return Err(type_error(span, "scalar initializer requires one expression"));
                        }
                        return self.check_object_initializer(value, ty, span, is_static);
                    }
                };
                if !array && is_union_type && !entries.is_empty() && !designated {
                    // Undesignated union initialization still selects only
                    // its first member. A later explicit .member, however,
                    // can replace the earlier selected arm as a whole.
                    return Err(type_error(span, if has_designators {
                        "union positional continuation requires a designator"
                    } else { "union initializer selects only its first member" }));
                }
                let checked = match self.check_object_initializer(
                    input, element, span, is_static
                ) {
                    Ok(checked) => checked,
                    // The flat representation cannot carry positional
                    // subobject paths. On the first non-braced aggregate
                    // initializer that fails to initialize the aggregate
                    // as a whole, restart the entire brace group through
                    // the same path-aware checker used for nested
                    // designators. This preserves the source-order cursor,
                    // overrides and zero-fill behavior in one place.
                    Err(_) if matches!(element.unqualified(),
                        CType::Struct { .. } | CType::Union { .. } | CType::Array(..))
                        && !matches!(input.without_location(), Expr::Initializer(_)) =>
                    {
                        return self.check_deep_initializer(
                            values, ty, span, is_static);
                    }
                    Err(error) => return Err(error),
                };
                if is_union_type {
                    // Every new explicit union selection completely replaces
                    // the previously active member, including any side effects.
                    entries.clear();
                } else if let Some(slots) = override_slots.as_mut() {
                    slots.insert(slot, entries.len());
                }
                entries.push((slot, checked));
                cursor = slot.checked_add(1)
                    .ok_or_else(|| type_error(span, "initializer cursor overflow"))?;
            }
            let entries = match override_slots {
                Some(slots) => {
                    #[cfg(test)]
                    self.initializer_shallow_scans
                        .set(self.initializer_shallow_scans.get() + entries.len());
                    entries.into_iter().enumerate().filter_map(|(index, (slot, value))| {
                        (slots.get(&slot) == Some(&index)).then_some((slot, value))
                    }).collect()
                }
                None => entries,
            };
            return Ok(CheckedExpr::value(ty.clone(),
                if has_designators {
                    CheckedExprKind::SparseInitializer(entries)
                } else {
                    CheckedExprKind::Initializer(
                        entries.into_iter().map(|(_, value)| value).collect())
                }));
        }
        if matches!(original, Expr::Designated { .. }) {
            return Err(type_error(span, "initializer designator requires enclosing braces"));
        }
        let expression = self.check_expr(original, span)?;
        if is_static {
            self.validate_static_initializer(&expression, original, ty, span)?;
        }
        if matches!((ty.unqualified(), original),
            (CType::Array(element, Some(_)), Expr::StringLiteral(_))
            if matches!(element.unqualified(), CType::Integer { rank: IntRank::Char, .. }))
        {
            // Retain literal bytes; array-to-pointer decay would lose the
            // source bytes needed to initialize the array.
            Ok(expression)
        } else {
            self.convert_for_assignment(expression, ty, original, span)
        }
    }

    fn check_global(&mut self, decl: Decl) -> Result<CheckedDecl, Diagnostic> {
        if decl.storage == StorageClass::Register {
            return Err(type_error(decl.span, "register storage class is not allowed at file scope"));
        }
        if decl.implicit_int {
            self.warn_implicit_int(decl.name_span.unwrap_or(decl.span), &decl.name, false);
        }
        let raw = self.resolve(&decl.ty, decl.span)?;
        let raw = self.try_complete_tag_type(raw)?;
        let ty = self.complete_string_array(raw, decl.init.as_ref(), decl.span)?;
        let kind = if matches!(ty, CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) { SymbolKind::Function } else { SymbolKind::Object };
        let symbol_attributes = self.merged_symbol_attributes(&decl.name, decl.symbol_attributes, kind == SymbolKind::Function, decl.span)?;
        if kind == SymbolKind::Object && !ty.is_object() {
            return Err(type_error(decl.span, "object cannot have void or function type"));
        }
        if kind == SymbolKind::Function && decl.init.is_some() {
            return Err(type_error(decl.span, "function declaration cannot have an initializer"));
        }
// C requires a file-scope object with internal linkage to have a
        // complete type at its declaration, not merely at TU finalization.
        // This differs from external-linkage tentative definitions, which
        // may be completed by a later tag definition.
        if kind == SymbolKind::Object && decl.storage.linkage_storage() == StorageClass::Static
            && ty.size_bytes(self.target).is_none()
        {
            return Err(type_error(decl.span,
                "file-scope static object requires a complete type"));
        }
        let defining = decl.init.is_some();
        self.declare_global(&decl.name, ty.clone(), kind, defining, decl.storage,
            decl.name_span.unwrap_or(decl.span))?;
        if kind == SymbolKind::Function {
            self.record_function_specifier(&decl.name, decl.is_inline, decl.storage, decl.span);
        }
        if let Some(label) = &decl.asm_label {
            let extern_object = kind == SymbolKind::Object
                && decl.storage == StorageClass::Extern
                && decl.init.is_none();
            if !(kind == SymbolKind::Function && decl.storage != StorageClass::Static)
                && !extern_object
            {
                return Err(type_error(decl.span,
                    "external asm linkage label requires an externally linked function or extern object declaration"));
            }
            let global = self.globals.get_mut(&decl.name).expect("declared global");
            if global.asm_label.as_ref().is_some_and(|prior| prior != label) {
                return Err(Diagnostic::coded(decl.span,
                    DiagnosticCode::SemanticConflictingDeclaration,
                    format!("conflicting asm linkage symbol for '{}'", decl.name)));
            }
            global.asm_label = Some(label.clone());
        }
        // A prior incomplete array declaration can be completed here; publish
        // the composite type to both the checked item and later references.
        let ty = self.global(&decl.name).expect("registered global").ty.clone();
        let initializer = decl.init.as_ref()
            .map(|value| self.check_object_initializer(value, &ty, decl.span, true))
            .transpose()?;
        let global = self.global(&decl.name).expect("registered global");
        let linkage = global.linkage;
        let asm_label = global.asm_label.clone();
        if symbol_attributes != SymbolAttributes::default() { self.symbol_attributes.insert(decl.name.clone(), symbol_attributes); }
        Ok(CheckedDecl {
            symbol_attributes,
            storage: decl.storage, runtime_bounds: Box::default(), is_inline: decl.is_inline, name: decl.name, ty, linkage, asm_label,
            initializer, span: decl.span,
        })
    }

    /// Discover all labels before checking jumps: forward targets are legal,
    /// and labels have function scope even when nested in compound statements.
    fn collect_function_labels(
        stmt: &Stmt, labels: &mut HashMap<String, Span>,
    ) -> Result<(), Diagnostic> {
        match stmt {
            Stmt::Label { name, span, body } => {
                if labels.insert(name.clone(), *span).is_some() {
                    return Err(type_error(*span, format!("duplicate label '{name}' in function")));
                }
                Self::collect_function_labels(body, labels)?;
            }
            Stmt::Block(stmts) => {
                for stmt in stmts {
                    Self::collect_function_labels(stmt, labels)?;
                }
            }
            Stmt::If { then, otherwise, .. } => {
                Self::collect_function_labels(then, labels)?;
                if let Some(otherwise) = otherwise {
                    Self::collect_function_labels(otherwise, labels)?;
                }
            }
            Stmt::While { body, .. } | Stmt::DoWhile { body, .. }
            | Stmt::Switch { body, .. } | Stmt::Case { body, .. }
            | Stmt::Default(body) => Self::collect_function_labels(body, labels)?,
            Stmt::For { init, body, .. } => {
                if let Some(init) = init {
                    Self::collect_function_labels(init, labels)?;
                }
                Self::collect_function_labels(body, labels)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// C register objects must be scalars; aggregate addressability is not
    /// modeled recursively, while direct address-of-register is rejected
    /// independently for every register object.
    fn register_object_allowed(ty: &CType) -> bool {
        ty.is_scalar()
    }

    /// A definition's parameter declarations can reference earlier parameters.
    /// Use a temporary lookup scope while capturing bounds; the ordinary
    /// body scope subsequently registers the checked parameters and warnings.
    fn resolve_definition_parameters(&mut self, func:&Function) -> Result<Vec<CheckedDecl>,Diagnostic> {
        self.locals.push(HashMap::new());
        let checked=(|| {
            let mut params = Vec::new();
            for param in &func.params {
                if !matches!(param.storage, StorageClass::Default | StorageClass::Register) {
                    return Err(type_error(param.span, "function parameter requires automatic or register storage"));
                }
                let (resolved,runtime_bounds) = self.resolve_local_type(&param.ty, param.span)?;
                let ty = self.adjust_parameter(resolved);
                let ty = self.complete_tag_type(ty, param.span)?;
                if !ty.is_object() {
                    return Err(type_error(param.span, "function parameter cannot have void or function type"));
                }
                if param.storage == StorageClass::Register
                    && !Self::register_object_allowed(&ty)
                {
                    return Err(type_error(param.span, "register parameter requires a scalar type"));
                }
                if !param.name.is_empty() {
                    let prior=self.locals.last_mut().expect("parameter scope").insert(param.name.clone(),Symbol {
                recovery_invalid: false,
                        ty:ty.clone(),kind:SymbolKind::Object,linkage:Linkage::None,defined:true,
                        asm_label:None,enum_value:None,is_register:param.storage==StorageClass::Register,
                        is_thread_local:false,local_name:None,old_style_signature:None,non_inline_or_extern:false,inline_declaration:None,
                    });
                    if prior.is_some() {
                        return Err(Diagnostic::coded(param.name_span.unwrap_or(param.span),DiagnosticCode::SemanticDuplicateDeclaration,
                            format!("duplicate parameter '{}'",param.name)));
                    }
                }
                params.push(CheckedDecl {
                    symbol_attributes: param.symbol_attributes,
                    storage: param.storage, runtime_bounds, is_inline: false, name: param.name.clone(), ty,
                    linkage: Linkage::None, asm_label: None, initializer: None, span: param.span,
                });
            }
            Ok(params)
        })();
        self.locals.pop();
        checked
    }

    /// Saved extent identities belong to the defining function, never to
    /// its externally visible signature. At prototype scope variable array
    /// bounds are unspecified; the checked local parameter retains its IDs.
    fn parameter_signature_type(ty:&CType)->CType {
        let recur=|inner:&CType| Box::new(Self::parameter_signature_type(inner));
        match ty {
            CType::VariableArray(element,_)=>CType::Array(recur(element),None),
            CType::Array(element,count)=>CType::Array(recur(element),*count),
            CType::Pointer(inner)=>CType::Pointer(recur(inner)),
            CType::Qualified(inner)=>CType::Qualified(recur(inner)),
            CType::Volatile(inner)=>CType::Volatile(recur(inner)),
            CType::Atomic(inner)=>CType::Atomic(recur(inner)),
            _=>ty.clone(),
        }
    }

    fn check_function(&mut self, func: Function) -> Result<CheckedFunction, Diagnostic> {
        if func.implicit_int {
            self.warn_implicit_int(func.name_span.unwrap_or(func.span), &func.name, true);
        }
        let symbol_attributes = self.merged_symbol_attributes(&func.name, func.symbol_attributes, true, func.span)?;
        if func.storage == StorageClass::Register {
            return Err(type_error(func.span, "function cannot have register storage class"));
        }
        let result = self.resolve(&func.result, func.span)?;
        let result = self.complete_tag_type(result, func.span)?;
        if matches!(result.unqualified(), CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
            return Err(type_error(func.span, "function cannot return a function"));
        }
        if matches!(result.unqualified(), CType::Array(..)) {
            return Err(type_error(func.span, "function cannot return an array"));
        }
        self.tags.borrow_mut().push(HashMap::new());
        let mut params = Vec::new();
        let mut signature = None;
        let mut function_labels = HashMap::new();
        let setup = (|| -> Result<(), Diagnostic> {
            params = self.resolve_definition_parameters(&func)?;
            let parameter_types = params.iter().map(|p| {
                let ty = p.ty.unqualified();
                if !func.old_style { return Self::parameter_signature_type(ty); }
                if matches!(ty, CType::Floating(mini_c_syntax::ast::FloatRank::Float)) {
                    CType::Floating(mini_c_syntax::ast::FloatRank::Double)
                } else { self.target.promote(ty) }
            }).collect();
            let built = if func.variadic {
                CType::VariadicFunction {
                    result: Box::new(result.clone()),
                    params: parameter_types,
                }
            } else {
                CType::Function {
                    result: Box::new(result.clone()),
                    params: parameter_types,
                }
            };
            // Resolve labels independently of ordinary lexical identifier scopes.
            // A jump may target a label declared later in the same function.
            Self::collect_function_labels(&func.body, &mut function_labels)?;
            // Register before checking the body: recursive calls are legal.
            let declaration_type = if func.old_style {
                if let Some(prior) = self.global(&func.name) {
                    if !matches!(&prior.ty, CType::UnprototypedFunction { .. })
                        && built.composite(&prior.ty).is_none()
                    {
                        return Err(Diagnostic::coded(func.span, DiagnosticCode::SemanticConflictingDeclaration,
                            format!("conflicting declaration of '{}'", func.name)));
                    }
                }
                CType::UnprototypedFunction { result: Box::new(result.clone()) }
            } else { built.clone() };
            self.declare_global(&func.name, declaration_type, SymbolKind::Function, true, func.storage,
                func.name_span.unwrap_or(func.span))?;
            self.record_function_specifier(&func.name, func.is_inline, func.storage, func.span);
            if func.old_style {
                self.globals.get_mut(&func.name).expect("registered function")
                    .old_style_signature = Some(built.clone());
            }
            signature = Some(built);
            Ok(())
        })();
        if let Err(error) = setup {
            self.pop_tag_scope();
            return Err(error);
        }
        let signature = signature.expect("function setup computes signature");
        self.locals.push(HashMap::new());
        self.push_warning_scope();
        self.function_labels = function_labels;
        self.result_ty = Some(result);
        self.current_signature = (!func.old_style).then_some(signature.clone());
        // C99 6.4.2.2: each function implicitly declares a static const
        // char array `__func__` immediately inside its outermost block.
        // Install it in the same scope as parameters, so nested blocks see
        // the array and sizeof does not decay it. A private name identifies
        // the separately stored object in native backends.
        let name_bytes = func.name.as_bytes();
        let name_size = u64::try_from(name_bytes.len())
            .ok().and_then(|n| n.checked_add(1))
            .ok_or_else(|| type_error(func.span, "__func__ name exceeds supported size"))?;
        let name_type = CType::Array(Box::new(
            CType::Integer {rank: IntRank::Char, unsigned: !self.target.char_is_signed }
                .with_const()), Some(name_size));
        let func_name_symbol = Symbol {
            recovery_invalid: false,
            ty: name_type, kind: SymbolKind::Object, linkage: Linkage::None,
            defined: true, asm_label: Some(implicit_function_name_symbol(&func.name)),
            enum_value: None, is_register: false, is_thread_local: false, local_name: None, old_style_signature: None, non_inline_or_extern: false, inline_declaration: None,
        };
        let scope = self.locals.last_mut().expect("function scope");
        scope.insert("__func__".into(), func_name_symbol.clone());
        // GNU C defines __PRETTY_FUNCTION__ identically to __func__ in C.
        scope.insert("__PRETTY_FUNCTION__".into(), func_name_symbol);
        for (parsed_param, param) in func.params.iter().zip(&params) {
            if let Err(err) = self.define_local(&param.name, param.ty.clone(),
                SymbolKind::Object, Linkage::None,
                parsed_param.storage == StorageClass::Register,
                parsed_param.name_span.unwrap_or(param.span)) {
                self.pop_tag_scope();
                self.pop_warning_scope();
                self.locals.pop();
                self.result_ty = None;
                self.current_signature = None;
                return Err(err);
            }
        }
        // Mark parameters distinctly for -Wunused-parameter after successful registration.
        for param in &func.params {
            if !param.name.is_empty() {
                self.register_warning_binding(&param.name,
                    param.name_span.unwrap_or(param.span), true,
                    param.symbol_attributes.unused);
            }
        }
        // Only the first violation is needed; a later extern or non-inline
        // declaration can turn this body into an ordinary external definition.
        self.checking_inline_body = self.global(&func.name).is_some_and(|s|
            s.inline_declaration.is_some() && !s.non_inline_or_extern);
        debug_assert!(self.inline_body_violation.borrow().is_none());
        // Function parameters and its outermost compound statement share one scope.
        let checked = match &func.body {
            Stmt::Block(stmts) => self.check_statements(stmts, func.span).map(CheckedStmt::Block),
            other => self.check_stmt(other, func.span),
        };
        self.pop_tag_scope();
        self.pop_warning_scope();
        self.locals.pop();
        self.result_ty = None;
        self.current_signature = None;
        self.function_labels.clear();
        self.checking_inline_body = false;
        let violation = self.inline_body_violation.get_mut().take();
        let scope_result = std::mem::take(&mut self.vm_scopes).finish();
        let body = checked?;
        scope_result?;
        if let Some(inline) = self.globals.get_mut(&func.name)
            .and_then(|s| s.inline_declaration.as_mut()) {
            inline.body_violation = violation;
        }
        let linkage = self.global(&func.name).expect("registered function").linkage;
        if symbol_attributes != SymbolAttributes::default() { self.symbol_attributes.insert(func.name.clone(), symbol_attributes); }
        // Local comma declaration groups end with this function; retain no
        // resolved local specifiers after its body has been checked.
        self.declaration_groups.borrow_mut().clear();
        Ok(CheckedFunction { linkage, symbol_attributes,
            inline_only_candidate: func.is_inline && func.storage == StorageClass::Default && linkage == Linkage::External,
            name: func.name, signature, params, body, span: func.span })
    }

    fn check_statements(&mut self, statements: &[Stmt], span: Span) -> Result<Vec<CheckedStmt>, Diagnostic> {
        // Ordinary compilation retains the fast, fail-first behavior.
        // Diagnostic recovery can instead continue through independent
        // statements at every brace nesting depth, including if/while bodies.
        if self.recovery_errors.is_none() {
            return statements.iter().map(|s| self.check_stmt(s, span)).collect();
        }
        let mut checked = Vec::with_capacity(statements.len());
        for statement in statements {
            if self.recovery_errors.as_ref()
                .is_some_and(|errors| errors.len() >= self.recovery_limit) {
                break;
            }
            // Recovery-only local snapshot. Global changes use undo logs,
            // avoiding O(total globals) clones on every statement.
            let local_snapshot = self.locals.clone();
            let tag_snapshot = self.tags.borrow().clone();
            let definitions_snapshot = self.tag_definitions.borrow().clone();
            let declaration_groups_snapshot = self.declaration_groups.borrow().clone();
            let loop_depth = self.loop_depth;
            let switches = self.switches.clone();
            let vm_scopes = self.vm_scopes.clone();
            // A rejected statement must not publish speculative warnings or
            // leave warning bindings for declarations that were rolled back.
            let warning_snapshot = self.warning_scopes.borrow().clone();
            let warning_count = self.emitted_warnings.len();
            let conversion_count = self.conversion_warnings.borrow().len();
            self.statement_undo.push(HashMap::new());
            let outer_dependency = self.recovery_dependency.replace(false);
            let result = self.check_stmt(statement, span);
            let dependent = self.recovery_dependency.replace(outer_dependency);
            let changed = self.statement_undo.pop().expect("statement transaction");
            match result {
                Ok(stmt) => checked.push(stmt),
                Err(error) => {
                    self.locals = local_snapshot;
                    *self.tags.borrow_mut() = tag_snapshot;
                    *self.tag_definitions.borrow_mut() = definitions_snapshot;
                    *self.declaration_groups.borrow_mut() = declaration_groups_snapshot;
                    self.loop_depth = loop_depth;
                    self.switches = switches;
                    self.vm_scopes = vm_scopes;
                    *self.warning_scopes.get_mut() = warning_snapshot;
                    self.emitted_warnings.truncate(warning_count);
                    self.conversion_warnings.get_mut().truncate(conversion_count);
                    self.restore_symbols(changed);
                    self.remember_invalid_local(statement);
                    self.recovery_item_invalid = true;
                    if !dependent {
                        self.recovery_errors.as_mut().expect("diagnostic collection").push(error);
                    }
                }
            }
        }
        Ok(checked)
    }

    /// Keep endpoint evaluation in a separate stack frame from recursive
    /// statement checking (notably large macro-expanded musl expressions).
    #[inline(never)]
    fn check_case_endpoint(&mut self,expr:&Expr,promoted:&CType,span:Span)
        ->Result<i128,Diagnostic>
    {
        let span=expr.location().unwrap_or(span);
        let value=self.check_expr(expr,span)?.rvalue();
        if !value.ty.is_integer() {
            return Err(type_error(span,"case label requires an integer constant expression"));
        }
        const_eval::evaluate(&self.convert(value,promoted),self.target)
            .map_err(|why|type_error(span,format!(
                "case label requires an integer constant expression: {why}")))
    }

    /// Validate a case interval separately from recursive statement checking.
    #[inline(never)]
    fn check_case_range(&mut self, value: &Expr, high: Option<&Expr>, span: Span)
        -> Result<(i128, i128), Diagnostic>
    {
        let case_span = value.location().unwrap_or(span);
        let context = self.switches.last().ok_or_else(||
            type_error(case_span, "case label outside switch"))?;
        if context.vm_region != self.vm_scopes.current() {
            return Err(type_error(case_span, "case label enters the scope of a variably modified identifier"));
        }
        let promoted = context.control_type.clone();
        let value=self.check_case_endpoint(value,&promoted,case_span)?;
        let high=match high {
            Some(expr)=>self.check_case_endpoint(expr,&promoted,case_span)?,
            None=>value,
        };
        if high<value {
            return Err(type_error(case_span,"reversed case range in switch"));
        }
        // Nonoverlapping intervals ordered by their converted lower
        // endpoint: only the predecessor and successor can overlap.
        let seen=&mut self.switches.last_mut().expect("active switch").seen_cases;
        if seen.range(..=value).next_back().is_some_and(|(_,end)|*end>=value)
            || seen.range(value..).next().is_some_and(|(start,_)|*start<=high) {
            return Err(type_error(case_span,format!(
                "duplicate case or overlapping case range {value} ... {high} in switch")));
        }
        seen.insert(value,high);
        Ok((value, high))
    }

    fn check_stmt(&mut self, stmt: &Stmt, span: Span) -> Result<CheckedStmt, Diagnostic> {
        if self.stmt_depth >= MAX_RECURSION_DEPTH {
            return Err(type_error(span,
                "statement nesting exceeds the supported compiler recursion limit"));
        }
        self.stmt_depth += 1;
        let result = self.check_stmt_inner(stmt, span);
        self.stmt_depth -= 1;
        result
    }

    fn check_static_assert(&mut self, assertion: &StaticAssert) -> Result<(), Diagnostic> {
        let condition = self.check_expr(&assertion.condition, assertion.span)?;
        let value = const_eval::evaluate(&condition, self.target).map_err(|why| type_error(
            assertion.span,
            format!("_Static_assert requires an integer constant expression: {why}"),
        ))?;
        if value == 0 {
            return Err(type_error(assertion.span, format!(
                "static assertion failed: \"{}\"",
                String::from_utf8_lossy(&assertion.message),
            )));
        }
        Ok(())
    }

    fn check_auto_local_decl(&mut self, decl: &Decl) -> Result<CheckedStmt, Diagnostic> {
        // Check before binding: the initializer may refer to an
        // outer object with this same source name. A private checked
        // name prevents either backend from capturing that reference
        // when allocating the new local before initialization.
        let original = decl.init.as_ref()
            .ok_or_else(|| type_error(decl.span, "__auto_type requires an initializer"))?;
        let value = self.check_expr(original, decl.span)?;
        if matches!(value.kind, CheckedExprKind::BitFieldMember(..)) {
            return Err(type_error(decl.span, "__auto_type cannot infer from a bit-field"));
        }
        let value = value.rvalue();
        let ty = value.ty.clone();
        if !ty.is_object() || ty.size_bytes(self.target).is_none() {
            return Err(type_error(decl.span, "__auto_type requires a complete object value"));
        }
        if !matches!(decl.storage, StorageClass::Default | StorageClass::Register) {
            return Err(type_error(decl.span, "unsupported storage class for __auto_type"));
        }
        if decl.storage == StorageClass::Register
            && !Self::register_object_allowed(&ty)
        {
            return Err(type_error(decl.span,
                "register local currently requires a scalar (integer, floating or pointer) type"));
        }
        let backing = if self.lookup(&decl.name).is_some() {
            let id = self.next_inferred_local_identity;
            self.next_inferred_local_identity = id.checked_add(1)
                .ok_or_else(|| type_error(decl.span, "inferred local identity overflow"))?;
            format!(".Lmini_c_inferred_{id}")
        } else { decl.name.clone() };
        self.define_local(&decl.name, ty.clone(), SymbolKind::Object, Linkage::None,
            decl.storage == StorageClass::Register,
            decl.name_span.unwrap_or(decl.span))?;
        if decl.symbol_attributes.unused {
            self.exempt_warning_binding(&decl.name);
        }
        if backing != decl.name {
            self.locals.last_mut().expect("local scope").get_mut(&decl.name)
                .expect("defined local").local_name = Some(backing.clone());
        }
        if ty.is_variably_modified() { self.vm_scopes.enter_declaration(); }
        Ok(CheckedStmt::Decl(CheckedDecl {
            symbol_attributes: decl.symbol_attributes, storage: decl.storage,
            runtime_bounds: Box::default(), is_inline: false,
            name: backing, ty, linkage: Linkage::None, asm_label: None,
            initializer: Some(value), span: decl.span,
        }))
    }

    fn check_local_decl(&mut self, decl: &Decl) -> Result<CheckedStmt, Diagnostic> {
        let (resolved, runtime_bounds) = self.resolve_local_type(&decl.ty, decl.span)?;
        let ty = self.complete_string_array(
            self.try_complete_tag_type(resolved)?,
            decl.init.as_ref(), decl.span)?;
        if matches!(ty.unqualified(),
            CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. })
        {
            // C11 6.7.1p7 / 6.2.2p5: block-scope function declarations
            // declare a function with linkage rather than a local object.
            if !matches!(decl.storage, StorageClass::Default | StorageClass::Extern) {
                return Err(type_error(decl.span,
                    "block-scope function declaration cannot have storage class other than extern"));
            }
            if decl.init.is_some() {
                return Err(type_error(decl.span, "function declaration cannot have an initializer"));
            }
            let name_span = decl.name_span.unwrap_or(decl.span);
            self.declare_global(&decl.name, ty, SymbolKind::Function, false, decl.storage, name_span)?;
            let global = self.global(&decl.name).expect("registered extern function");
            let linkage = global.linkage;
            let composite = global.ty.clone();
            if let Some(existing) = self.locals.last_mut().expect("local scope").get_mut(&decl.name) {
                if existing.kind == SymbolKind::Function && existing.linkage != Linkage::None {
                    existing.ty = composite;
                    existing.linkage = linkage;
                    return Ok(CheckedStmt::Tag);
                }
            }
            self.define_local(&decl.name, composite, SymbolKind::Function, linkage, false, name_span)?;
            return Ok(CheckedStmt::Tag);
        }
        if ty.is_variably_modified() {
            if decl.storage == StorageClass::Extern {
                return Err(type_error(decl.span, "variably modified object cannot have linkage"));
            }
            if ty.is_variable_array() && decl.storage == StorageClass::Static {
                return Err(type_error(decl.span, "variable length array cannot have static storage duration"));
            }
            if ty.is_variable_array() && decl.init.is_some() {
                return Err(type_error(decl.span, "variable length array cannot have an initializer"));
            }
        }
        if decl.storage != StorageClass::Extern
            && ty.size_bytes(self.target).is_none()
            && !ty.is_variable_array()
        {
            return Err(type_error(decl.span, "incomplete local object type"));
        }
        if !ty.is_object() {
            return Err(type_error(decl.span, "local variable cannot have void or function type"));
        }
        if decl.storage == StorageClass::Static && !ty.is_const_object() {
            self.note_inline_violation(decl.span, ||
                format!("inline-only definition cannot define modifiable static object '{}'", decl.name));
        }
        // Register is a storage-duration hint, not permission to take
        // the address of an object. Share scalar eligibility with
        // parameters; aggregates remain excluded until recursive
        // addressability can be modeled.
        if decl.storage == StorageClass::Register
            && !Self::register_object_allowed(&ty)
        {
            return Err(type_error(decl.span,
                "register local currently requires a scalar (integer, floating or pointer) type"));
        }
        if decl.storage == StorageClass::Extern {
            if decl.init.is_some() {
                return Err(type_error(decl.span, "block-scope extern cannot have an initializer"));
            }
            self.declare_global(&decl.name, ty.clone(), SymbolKind::Object, false, decl.storage,
                decl.name_span.unwrap_or(decl.span))?;
        }
        let (linkage, binding_ty) = if decl.storage == StorageClass::Extern {
            let global = self.global(&decl.name).expect("registered extern");
            (global.linkage, global.ty.clone())
        } else { (Linkage::None, ty.clone()) };
        if decl.storage == StorageClass::Extern {
            if let Some(existing) = self.locals.last_mut().expect("local scope").get_mut(&decl.name) {
                if existing.kind == SymbolKind::Object && existing.linkage != Linkage::None {
                    existing.ty = binding_ty.clone();
                    existing.linkage = linkage;
                    return Ok(CheckedStmt::Decl(CheckedDecl {
                        symbol_attributes: decl.symbol_attributes,
                        storage: decl.storage, runtime_bounds, is_inline: false, name: decl.name.clone(),
                        ty: binding_ty, linkage, asm_label: None,
                        initializer: None, span: decl.span,
                    }));
                }
            }
        }
        self.define_local(&decl.name, binding_ty.clone(), SymbolKind::Object, linkage,
            decl.storage == StorageClass::Register,
            decl.name_span.unwrap_or(decl.span))?;
        if decl.symbol_attributes.unused {
            self.exempt_warning_binding(&decl.name);
        }
        // Static storage duration is independent of C linkage. Assign
        // a private backing identity before checking the initializer
        // so a declaration can refer to its own address.
        let backing = if decl.storage == StorageClass::Static {
            let id = self.next_block_static_identity;
            self.next_block_static_identity = id.checked_add(1)
                .ok_or_else(|| type_error(decl.span, "static object identity overflow"))?;
            let symbol = format!(".Lmini_c_block_static_{id}");
            self.locals.last_mut().expect("local scope").get_mut(&decl.name)
                .expect("registered local").asm_label = Some(symbol.clone());
            Some(symbol)
        } else { None };
        let initializer = decl.init.as_ref()
            .map(|value| self.check_object_initializer(value, &ty, decl.span,
                decl.storage == StorageClass::Static))
            .transpose()?;
        if ty.is_variably_modified() { self.vm_scopes.enter_declaration(); }
        Ok(CheckedStmt::Decl(CheckedDecl {
            symbol_attributes: decl.symbol_attributes,
            storage: decl.storage, runtime_bounds, is_inline: false, name: decl.name.clone(), ty: binding_ty,
            linkage, asm_label: backing,
            initializer, span: decl.span,
        }))
    }

    fn validate_for_init_declaration(stmt: &Stmt, span: Span) -> Result<(), Diagnostic> {
        let check_decl = |decl: &Decl| -> Result<(), Diagnostic> {
            match decl.storage {
                StorageClass::Default | StorageClass::Register => Ok(()),
                StorageClass::Static => Err(type_error(decl.span,
                    format!("declaration of static variable '{}' in for-loop initializer", decl.name))),
                StorageClass::Extern => Err(type_error(decl.span,
                    format!("declaration of extern variable '{}' in for-loop initializer", decl.name))),
                _ => Err(type_error(decl.span,
                    format!("for-loop initializer declaration of '{}' requires automatic or register storage",
                        decl.name))),
            }
        };
        match stmt {
            Stmt::Decl(decl) => check_decl(decl),
            Stmt::DeclGroup(decls) => {
                for decl in decls { check_decl(decl)?; }
                Ok(())
            }
            Stmt::Typedef(decl) => Err(type_error(decl.span,
                "for-loop initializer declaration cannot be a typedef")),
            Stmt::Tag(_) => Err(type_error(span,
                "for-loop initializer declaration must declare an object")),
            _ => Err(type_error(span,
                "for-loop initializer declaration must declare objects with automatic or register storage")),
        }
    }

    fn check_stmt_inner(&mut self, stmt: &Stmt, span: Span) -> Result<CheckedStmt, Diagnostic> {
        Ok(match stmt {
            Stmt::Block(stmts) => {
                let vm_region = self.vm_scopes.current();
                self.locals.push(HashMap::new());
                self.push_warning_scope();
                self.tags.borrow_mut().push(HashMap::new());
                let inner = self.check_statements(stmts, span);
                self.pop_tag_scope();
                self.pop_warning_scope();
                self.locals.pop();
                self.vm_scopes.leave_scope(vm_region);
                CheckedStmt::Block(inner?)
            }
            Stmt::Tag(ty) => {
                self.declare_tag_only(ty, span)?;
                CheckedStmt::Tag
            }
            Stmt::StaticAssert(assertion) => {
                self.check_static_assert(assertion)?;
                CheckedStmt::Tag
            }
            Stmt::Decl(decl) if decl.ty==Type::AutoType => self.check_auto_local_decl(decl)?,
            Stmt::Decl(decl) => self.check_local_decl(decl)?,
            Stmt::DeclGroup(declarations) => {
                let mut checked = Vec::with_capacity(declarations.len());
                for decl in declarations {
                    checked.push(if decl.ty == Type::AutoType {
                        self.check_auto_local_decl(decl)?
                    } else {
                        self.check_local_decl(decl)?
                    });
                }
                CheckedStmt::DeclGroup(checked)
            }
            Stmt::Typedef(decl) => {
                let (ty, runtime_bounds) = self.resolve_local_type(&decl.ty, decl.span)?;
                self.define_local(&decl.name, ty.clone(), SymbolKind::Typedef, Linkage::None,
                    false, decl.name_span.unwrap_or(decl.span))?;
                if ty.is_variably_modified() { self.vm_scopes.enter_declaration(); }
                CheckedStmt::Typedef { name: decl.name.clone(), ty, runtime_bounds }
            }
            Stmt::Expr(expr) => {
                CheckedStmt::Expr(expr.as_ref().map(|e| self.check_expr(e, span)).transpose()?)
            }
            Stmt::BasicAsm { template, span } => CheckedStmt::BasicAsm {
                template: template.clone(), span: *span,
            },
            Stmt::ExtendedAsm { template, outputs, inputs, clobbers, span } => {
                // Resolve names only; physical instruction meanings stay opaque
                // to the source checker, TypeId, and register allocator.
                let names=outputs.iter().chain(inputs.iter())
                    .map(|operand|operand.name.as_deref()).collect::<Vec<_>>();
                let template=asm_names::positional_template(template,&names)
                    .map_err(|error|type_error(*span,error))?;
                // P11: one GP output and one genuine memory output can
                // share the same opaque assembler block, in either order.
                // Its single r input belongs to the memory output width,
                // and neither output's C lvalue may be implicitly scalarized.
                // Additional independent register results require a multi-
                // result machine contract, not speculative source admission.
                let dual_gp_plan=asm_output_roles::plan_dual_gp(
                    &outputs.iter().map(|o|o.constraint.as_str()).collect::<Vec<_>>(),
                    &inputs.iter().map(|i|i.constraint.as_str()).collect::<Vec<_>>(),
                );
                let dual_gp_results=dual_gp_plan.is_some();
                let group_gp_plan=asm_output_roles::plan_gp_output_group(
                    &outputs.iter().map(|o|o.constraint.as_str()).collect::<Vec<_>>(),
                    &inputs.iter().map(|i|i.constraint.as_str()).collect::<Vec<_>>(),
                );
                let group_gp_results=group_gp_plan.is_some();
                // Reviewed fixed-register groups resolve every input to a
                // physical register, whether the source spells it as an
                // independent letter or as a GNU numeric matching
                // constraint tied to the output sharing that register.
                let fixed_register_plan=asm_output_roles::plan_fixed_register_group(
                    &outputs.iter().map(|o|o.constraint.as_str()).collect::<Vec<_>>(),
                    &inputs.iter().map(|i|i.constraint.as_str()).collect::<Vec<_>>(),
                );
                // The cpuid machine contract is decided by the checked
                // constraint plan, not by template text: GCC's cpuid.h
                // ties its leaf/subleaf inputs to the EAX/ECX outputs
                // with "0"/"2", while the reviewed bootstrap form uses
                // independent "a"/"c" letters for the same registers.
                let cpuid_contract = matches!(template.trim(), "cpuid" | "cpuid;")
                    && fixed_register_plan.as_ref()
                        .is_some_and(|plan|plan.is_reviewed_cpuid());
                let xgetbv_contract = matches!(template.trim(), "xgetbv" | "xgetbv;")
                    && outputs.len()==2 && inputs.len()==1
                    && outputs.iter().map(|o|o.constraint.as_str()).eq(["=a","=d"])
                    && inputs.iter().map(|i|i.constraint.as_str()).eq(["c"]);
                let mixed_gp_memory=outputs.len()==2 && inputs.len()==1
                    && inputs[0].constraint=="r"
                    && outputs.iter().filter(|o|
                        matches!(o.constraint.as_str(),"=r"|"=&r")).count()==1
                    && outputs.iter().filter(|o|
                        matches!(o.constraint.as_str(),"=m"|"+m")).count()==1;
                if !mixed_gp_memory && !dual_gp_results
                    && !group_gp_results && !cpuid_contract && !xgetbv_contract && outputs.len()>1 {
                    return Err(type_error(*span,
                        "extended asm supports one output or a reviewed two-output GP/memory pair"));
                }
                let max_inputs = if outputs.is_empty() { 6 } else { 2 };
                if inputs.len() > max_inputs {
                    return Err(type_error(*span, if outputs.is_empty() {
                        "extended asm supports at most six input operands without outputs"
                    } else {
                        "extended asm supports at most two input operands"
                    }));
                }
                let mut checked_outputs=Vec::new();
                for (output_index,output) in outputs.iter().enumerate() {
                    // GNU alternatives are selected once for the statement.
                    // Checked IR sees only that plan's precise GP role; all
                    // operand labels retain their original positional index.
                    let effective_constraint=dual_gp_plan
                        .map(|plan|plan.output_constraint(output_index))
                        .or_else(||group_gp_plan.as_ref().map(|plan|
                            plan.output_constraint(output_index)))
                        .unwrap_or(output.constraint.as_str());
                    if !cpuid_contract && !xgetbv_contract
                        && !matches!(effective_constraint,"=r"|"+r"|"=&r"|"=m"|"+m") {
                        return Err(type_error(output.span,"extended asm output requires reviewed GP, =m or +m memory constraint"));
                    }
                    // Register results still require a checked local name;
                    // "=m"/"+m" and reviewed cpuid instead bind a genuine
                    // checked addressable C lvalue, such as *p, p[i], s.field,
                    // or a writable local scalar.
                    if !matches!(effective_constraint,"=m"|"+m")
                        && !cpuid_contract
                        && !matches!(output.expr.without_location(),Expr::Name(_)) {
                        return Err(type_error(output.span,"extended asm output currently requires local variable"));
                    }
                    let expr=self.check_expr(&output.expr,output.span)?;
                    if expr.category!=Category::LValue
                        || matches!(expr.ty,CType::Qualified(_))
                        || !matches!(expr.ty.unqualified(),CType::Integer { .. })
                        || !matches!(expr.ty.size_bytes(self.target),Some(4|8))
                    {
                        return Err(type_error(output.span,"extended asm output must be writable i32/i64 lvalue"));
                    }
                    if cpuid_contract && expr.ty.size_bytes(self.target)!=Some(4) {
                        return Err(type_error(output.span,"cpuid output must be writable 32-bit integer lvalue"));
                    }
                    if xgetbv_contract && expr.ty.size_bytes(self.target)!=Some(4) {
                        return Err(type_error(output.span,"xgetbv output must be writable 32-bit integer lvalue"));
                    }
                    checked_outputs.push(CheckedAsmOperand {
                        constraint:effective_constraint.to_owned(),expr,
                    });
                }
                // GNU extended asm is opaque to the C checker: the template
                // is NOT an instruction list or a semantic description.
                // Validate only C-side operand constraints and lvalues here.
                // Target-specific encoding/physical RA remains the compiler
                // backend's responsibility, with fail-closed diagnostics there.
                // In particular, "cc" is a *declaration*, not a condition
                // requiring the checker to recognize an arithmetic mnemonic.
                let gp_memory_read=inputs.len()==1 && inputs[0].constraint=="m";
                if gp_memory_read &&
                    (checked_outputs.len()!=1 || checked_outputs[0].constraint!="=r")
                {
                    return Err(type_error(*span,
                        "ASM3 memory input requires one =r output"));
                }
                let gp_memory_write=checked_outputs.len()==1
                    && checked_outputs[0].constraint=="=m";
                if gp_memory_write &&
                    (inputs.len()!=1 || inputs[0].constraint!="r")
                {
                    return Err(type_error(*span,
                        "ASM3 =m memory output requires exactly one r input"));
                }
                let gp_memory_rmw=checked_outputs.len()==1
                    && checked_outputs[0].constraint=="+m";
                if gp_memory_rmw &&
                    (inputs.len()!=1 || inputs[0].constraint!="r")
                {
                    return Err(type_error(*span,
                        "ASM3 +m memory output requires exactly one r input"));
                }
                // +r reads and writes operand %0 with no separate input. Numeric
                // 0 ties an input to the sole =r output. An =&r early-
                // clobber output instead needs one independent r input:
                // the machine allocator must keep its result distinct from
                // all input registers. Other constraints still fail closed.
                if !checked_outputs.is_empty() && !mixed_gp_memory
                    && !dual_gp_results && !group_gp_results
                    && !cpuid_contract && !xgetbv_contract {
                    let out=&checked_outputs[0];
                    if out.constraint=="+r" && !inputs.is_empty() {
                        return Err(type_error(*span,"+r output cannot have a separate input in the bounded ASM2 form"));
                    }
                    if out.constraint=="=&r" &&
                        (inputs.is_empty() || inputs.len()>2
                            || inputs.iter().any(|i|i.constraint!="r")) {
                        return Err(type_error(*span,"=&r requires one or two independent r inputs"));
                    }
                    if inputs.len()==2 && out.constraint!="=&r" {
                        return Err(type_error(*span,"two GP inputs require one =&r early-clobber output"));
                    }
                }
                let mut checked_inputs=Vec::new();
                for input in inputs {
                    let group_input=group_gp_plan.as_ref()
                        .map(|plan|plan.input_constraint());
                    let effective_constraint=if let Some(plan)=dual_gp_plan {
                        plan.input_constraint()
                    } else {group_input.as_deref().unwrap_or(input.constraint.as_str())};
                    if !cpuid_contract && !xgetbv_contract
                        && !matches!(effective_constraint,"r"|"0"|"1"|"m")
                        && !(group_gp_results
                            && asm_output_roles::matching_constraint_index(effective_constraint).is_some())
                    {
                        return Err(type_error(input.span,"extended asm input requires r, matching 0 or reviewed m"));
                    }
                    if input.constraint=="m" && !gp_memory_read {
                        return Err(type_error(input.span,"ASM3 memory input requires one reviewed mov"));
                    }
                    if matches!(effective_constraint,"0"|"1")
                        && !dual_gp_results && !group_gp_results
                        && !cpuid_contract && !xgetbv_contract
                        && (checked_outputs.len()!=1 || effective_constraint!="0"
                            || checked_outputs[0].constraint!="=r") {
                        return Err(type_error(input.span,
                            "matching input requires a non-early GP output"));
                    }
                    let expr=self.check_expr(&input.expr,input.span)?;
                    let is_int_scalar = matches!(expr.ty.unqualified(), CType::Integer { .. })
                        && matches!(expr.ty.size_bytes(self.target), Some(4 | 8));
                    let is_ptr_scalar = matches!(expr.ty.unqualified(), CType::Pointer(_))
                        && !expr.ty.contains_volatile()
                        && !expr.ty.contains_atomic()
                        && expr.ty.size_bytes(self.target) == Some(8);
                    if !is_int_scalar && !is_ptr_scalar {
                        return Err(type_error(input.span,"extended asm input must be i32/i64 scalar or non-volatile/non-atomic 64-bit pointer"));
                    }
                    if cpuid_contract && (!is_int_scalar || expr.ty.size_bytes(self.target)!=Some(4)) {
                        return Err(type_error(input.span,"cpuid input must be 32-bit integer scalar"));
                    }
                    if xgetbv_contract && (!is_int_scalar || expr.ty.size_bytes(self.target)!=Some(4)) {
                        return Err(type_error(input.span,"xgetbv input must be 32-bit integer scalar"));
                    }
                    if gp_memory_read && (!is_int_scalar || expr.category!=Category::LValue
                        || expr.ty.size_bytes(self.target)
                            !=checked_outputs[0].expr.ty.size_bytes(self.target))
                    {
                        return Err(type_error(input.span,
                            "ASM3 memory input must be an addressable same-width i32/i64 C lvalue"));
                    }
                    if mixed_gp_memory && expr.ty.size_bytes(self.target)
                        !=checked_outputs.iter()
                            .find(|o|matches!(o.constraint.as_str(),"=m"|"+m"))
                            .and_then(|o|o.expr.ty.size_bytes(self.target))
                    {
                        return Err(type_error(input.span,
                            "ASM3 mixed GP/memory input must match the memory object width"));
                    }
                    if (gp_memory_write || gp_memory_rmw) && expr.ty.size_bytes(self.target)
                        !=checked_outputs[0].expr.ty.size_bytes(self.target)
                    {
                        return Err(type_error(input.span,
                            "ASM3 memory output/RMW GP input must match its object width"));
                    }
                    if let Some(index)=group_gp_plan.as_ref().and_then(|p|p.input_tie) {
                        if expr.ty.size_bytes(self.target)
                            !=checked_outputs[index].expr.ty.size_bytes(self.target)
                        {
                            return Err(type_error(input.span,
                                "ASM3 group matching input/output widths disagree"));
                        }
                    } else if let Some(tied_index)=dual_gp_plan.and_then(|p|p.input_tie) {
                        if expr.ty.size_bytes(self.target)
                            !=checked_outputs[tied_index as usize].expr.ty.size_bytes(self.target)
                        {
                            return Err(type_error(input.span,
                                "ASM3 tied input and selected GP output widths must agree"));
                        }
                    } else if effective_constraint=="0" &&
                        expr.ty.size_bytes(self.target)!=checked_outputs[0].expr.ty.size_bytes(self.target)
                    {
                        return Err(type_error(input.span,"matching 0 input/output GP widths must agree"));
                    }
                    if inputs.len()==2 && !checked_outputs.is_empty() &&
                        expr.ty.size_bytes(self.target)!=checked_outputs[0].expr.ty.size_bytes(self.target)
                    {
                        return Err(type_error(input.span,
                            "two independent ASM2 GP input widths must match the output"));
                    }
                    checked_inputs.push(CheckedAsmOperand{
                        constraint:effective_constraint.to_owned(),
                        expr:if gp_memory_read {expr} else {expr.rvalue()},
                    });
                }
                // P14: GCC clobber *names* are not the x86 operand register
                // spelling set. GCC accepts eax/rax but does not recognize
                // r8d/r9d/r10d/r11d as clobber names. Preserve architectural
                // numbers for alias interference; reject invalid source names.
                // RSP, RBP and preserved GP registers remain unsupported.
                // This does not authorize arbitrary source templates.
                let gp_clobber=|name:&str|->Option<u8> {Some(match name {
                    "eax"|"rax"=>0, "ecx"|"rcx"=>1, "edx"|"rdx"=>2,
                    "esi"|"rsi"=>6, "edi"|"rdi"=>7,
                    "r8"=>8, "r9"=>9,
                    "r10"=>10, "r11"=>11,
                    _=>return None,
                })};
                let mut clobbered_gp=0u16;
                for (index,clobber) in clobbers.iter().enumerate() {
                    if let Some(reg)=gp_clobber(clobber) {
                        if outputs.len()!=1 && !mixed_gp_memory
                            && !dual_gp_results && !group_gp_results {
                            return Err(type_error(*span,
                                "explicit GP clobbers require a checked GP asm output contract"));
                        }
                        let bit=1u16 << reg;
                        if clobbered_gp & bit != 0 {
                            return Err(type_error(*span,
                                "duplicate aliased extended asm GP clobber"));
                        }
                        clobbered_gp |= bit;
                    } else if !matches!(clobber.as_str(),"memory"|"cc") {
                        return Err(type_error(*span,
                            format!("unsupported extended asm clobber #{index}: {clobber}")));
                    }
                    if clobbers[..index].contains(clobber) {
                        return Err(type_error(*span,"duplicate extended asm clobber"));
                    }
                }
                CheckedStmt::ExtendedAsm {
                    template:template.clone(),
                    outputs:checked_outputs,inputs:checked_inputs,
                    clobbers:clobbers.clone(),span:*span,
                }
            },
            Stmt::MustTailReturn(value) => {
                // Clang's musttail is a statement-level semantic promise:
                // no arithmetic, conditional or cast may hide a different
                // call/return ABI. Direct and indirect function designators
                // are both valid if the *checked* callee has precisely the
                // caller's fixed C prototype. The target pointer and its
                // operands are evaluated by ordinary checked call semantics.
                let Expr::Call(_,_) = value.without_location() else {
                    return Err(type_error(span,"musttail return requires a function call"));
                };
                let Some(caller)=self.current_signature.as_ref() else {
                    return Err(type_error(span,"musttail requires a fixed-prototype caller"));
                };
                let caller=caller.clone();
                let typed=self.check_expr(value,span)?;
                let CheckedExprKind::Call(callee,_) = &typed.kind else {
                    return Err(type_error(span,"musttail return must remain an ordinary checked call"));
                };
                let callee_signature=match callee.ty.unqualified() {
                    CType::Function {..} => callee.ty.unqualified(),
                    CType::Pointer(inner) if matches!(inner.unqualified(),CType::Function{..}) =>
                        inner.unqualified(),
                    _=>return Err(type_error(span,
                        "musttail requires a fixed nonvariadic C function-pointer or direct callee")),
                };
                if !callee_signature.same_type(&caller) {
                    return Err(type_error(span,
                        "musttail requires identical fixed caller and callee signatures"));
                }
                let CType::Function{result,params}=&caller else {
                    return Err(type_error(span,"musttail requires a nonvariadic C prototype"));
                };
                // Target register counts belong to backend ABI admission.
                // Here reject classes that cannot be faithfully encoded by
                // the current generic GP-only required-call TypeId opcode.
                let gp=|ty:&CType,allow_void:bool|match ty.unqualified() {
                    CType::Void=>allow_void,
                    CType::Integer{rank,..}=>matches!(self.target.bits(*rank),32|64),
                    CType::Pointer(_)=>self.target.pointer_bits==64,
                    _=>false,
                };
                if !gp(result,true) || !params.iter().all(|param|gp(param,false)) {
                    return Err(type_error(span,
                        "musttail currently supports only 32/64-bit GP arguments and scalar or void results"));
                }
                if !typed.ty.unqualified().same_type(result) {
                    return Err(type_error(span,"musttail return result cannot be implicitly converted"));
                }
                CheckedStmt::MustTailReturn(typed)
            }
            Stmt::Return(value) => {
                let expected = self.result_ty.clone().expect("return outside function");
                let checked = match (value, &expected) {
                    (None, CType::Void) => None,
                    (None, _) => return Err(type_error(span, "non-void function must return a value")),
                    (Some(_), CType::Void) => return Err(type_error(span, "void function cannot return a value")),
                    (Some(value), _) => {
                        let expr = self.check_expr(value, span)?;
                        Some(self.convert_for_assignment(expr, &expected, value,
                            value.location().unwrap_or(span))?)
                    }
                };
                CheckedStmt::Return(checked)
            }
            Stmt::If { cond, then, otherwise } => {
                let cond = self.check_condition(cond, span)?;
                let then = Box::new(self.check_stmt(then, span)?);
                let otherwise = otherwise.as_ref().map(|s| self.check_stmt(s, span).map(Box::new)).transpose()?;
                CheckedStmt::If { cond, then, otherwise }
            }
            Stmt::While { cond, body } => {
                let cond = self.check_condition(cond, span)?;
                self.loop_depth += 1;
                let body_result = self.check_stmt(body, span);
                self.loop_depth -= 1;
                CheckedStmt::While { cond, body: Box::new(body_result?) }
            }
            Stmt::DoWhile { body, cond } => {
                self.loop_depth += 1;
                let body_result = self.check_stmt(body, span);
                self.loop_depth -= 1;
                let body = Box::new(body_result?);
                let cond = self.check_condition(cond, span)?;
                CheckedStmt::DoWhile { body, cond }
            }
            Stmt::For { init, cond, step, body } => {
                // The initializer's identifiers and tags remain visible in
                // the condition, increment and body, but not after the loop.
                let vm_region = self.vm_scopes.current();
                self.locals.push(HashMap::new());
                self.push_warning_scope();
                self.tags.borrow_mut().push(HashMap::new());
                let checked = (|| -> Result<CheckedStmt, Diagnostic> {
                    let init = match init.as_deref() {
                        None => None,
                        Some(stmt @ (Stmt::Decl(_) | Stmt::DeclGroup(_))) => {
                            Self::validate_for_init_declaration(stmt, span)?;
                            let checked = self.check_stmt(stmt, span)?;
                            let init_span = match stmt {
                                Stmt::Decl(decl) => decl.span,
                                Stmt::DeclGroup(decls) => decls.first().map_or(span, |decl| decl.span),
                                _ => span,
                            };
                            if self.tags.borrow().last().is_some_and(|scope| !scope.is_empty()) {
                                return Err(type_error(init_span,
                                    "for-loop initializer declaration cannot declare a tag"));
                            }
                            if self.locals.last().is_some_and(|scope|
                                scope.values().any(|symbol| symbol.kind != SymbolKind::Object))
                            {
                                return Err(type_error(init_span,
                                    "for-loop initializer declaration must declare objects with automatic or register storage"));
                            }
                            Some(Box::new(checked))
                        }
                        Some(stmt @ Stmt::Expr(_)) => Some(Box::new(self.check_stmt(stmt, span)?)),
                        Some(other) => {
                            Self::validate_for_init_declaration(other, span)?;
                            None
                        }
                    };
                    let cond = cond.as_ref()
                        .map(|expr| self.check_condition(expr, span))
                        .transpose()?;
                    let step = step.as_ref()
                        .map(|expr| self.check_expr(expr, span).map(CheckedExpr::rvalue))
                        .transpose()?;
                    self.loop_depth += 1;
                    let body = self.check_stmt(body, span);
                    self.loop_depth -= 1;
                    Ok(CheckedStmt::For(Box::new(CheckedFor {
                        init, cond, step, body: Box::new(body?),
                    })))
                })();
                self.pop_tag_scope();
                self.pop_warning_scope();
                self.locals.pop();
                self.vm_scopes.leave_scope(vm_region);
                checked?
            }
            Stmt::Switch { control, body } => {
                let control_span = control.location().unwrap_or(span);
                let control = self.check_expr(control, control_span)?.rvalue();
                if !control.ty.is_integer() {
                    return Err(type_error(control_span,
                        "switch controlling expression requires an integer type"));
                }
                let promoted = control.integer_promotion_type(self.target);
                let control = self.convert(control, &promoted);
                self.switches.push(SwitchContext {
                    control_type: promoted,
                    seen_cases: BTreeMap::new(),
                    seen_default: false,
                    vm_region: self.vm_scopes.current(),
                });
                // Always pop the active switch even after a body error.
                let checked = self.check_stmt(body, span);
                self.switches.pop();
                CheckedStmt::Switch { control, body: Box::new(checked?) }
            }
            Stmt::Case { value, high, body } => {
                let (value, high) = self.check_case_range(value, high.as_deref(), span)?;
                CheckedStmt::Case { value, high, body: Box::new(self.check_stmt(body, span)?) }
            }
            Stmt::Default(body) => {
                let context = self.switches.last_mut().ok_or_else(||
                    type_error(span, "default label outside switch"))?;
                if context.vm_region != self.vm_scopes.current() {
                    return Err(type_error(span, "default label enters the scope of a variably modified identifier"));
                }
                if context.seen_default {
                    return Err(type_error(span, "duplicate default label in switch"));
                }
                context.seen_default = true;
                CheckedStmt::Default(Box::new(self.check_stmt(body, span)?))
            }
            Stmt::Label { name, body, .. } => {
                self.vm_scopes.label(name);
                CheckedStmt::Label {
                    name: name.clone(),
                    body: Box::new(self.check_stmt(body, span)?),
                }
            }
            Stmt::Goto { target, span } => {
                if !self.function_labels.contains_key(target) {
                    return Err(type_error(*span, format!("goto to undefined label '{target}'")));
                }
                self.vm_scopes.jump(target, *span);
                CheckedStmt::Goto { target: target.clone() }
            }
            Stmt::Break => {
                if self.loop_depth == 0 && self.switches.is_empty() {
                    return Err(type_error(span, "break outside loop or switch"));
                }
                CheckedStmt::Break
            }
            Stmt::Continue => {
                if self.loop_depth == 0 { return Err(type_error(span, "continue outside loop")); }
                CheckedStmt::Continue
            }
        })
    }

    fn check_condition(&mut self, cond: &Expr, span: Span) -> Result<CheckedExpr, Diagnostic> {
        let span = cond.location().unwrap_or(span);
        let typed = self.check_expr(cond, span)?.rvalue();
        if !typed.ty.is_scalar() {
            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidCondition,
                "condition requires a scalar type"));
        }
        Ok(typed)
    }

    /// Check storage duration at the resolved address root, not its spelling.
    fn static_address_root(&self, expr: &CheckedExpr) -> bool {
        match &expr.kind {
            CheckedExprKind::Name(name) => is_private_block_static_symbol(name)
                || self.lookup(name).is_some_and(|s|
                    matches!(s.kind, SymbolKind::Object | SymbolKind::Function)
                        && s.linkage != Linkage::None && !s.is_thread_local),
            CheckedExprKind::StaticCompoundLiteral { .. } |
            CheckedExprKind::StringLiteral(_) => true,
            _ => false,
        }
    }

    fn validate_static_initializer(
        &self, expression: &CheckedExpr, original: &Expr, ty: &CType, span: Span
    ) -> Result<(), Diagnostic> {
        let span = original.location().unwrap_or(span);
        let original = original.without_location();
        // Const storage still has ordinary static initialization rules.
        let ty = ty.unqualified();
        if let CType::Array(element, Some(_)) = ty {
            if matches!(original, Expr::StringLiteral(_))
                && matches!(element.unqualified(), CType::Integer { rank: IntRank::Char, .. })
            {
                return Ok(());
            }
        }
        if matches!(ty, CType::Array(..)) {
            // Other aggregates still require dedicated initializer checking.
            return Err(type_error(span, "array initializer requires aggregate initialization support"));
        }
        if ty.is_integer() {
            let strict_failure = if expression.ty.is_integer() {
                match const_eval::evaluate(expression, self.target) {
                    Ok(_) => return Ok(()),
                    Err("not an integer constant expression") =>
                        Some("not an integer constant expression"),
                    Err(why) => return Err(type_error(span,
                        format!("initializer is not a valid integer constant expression: {why}"))),
                }
            } else {
                None
            };
            if let Err(why) = const_eval::evaluate_arithmetic_as(expression, ty, self.target) {
                if !const_eval::static_integer_address(expression, self.target)
                    .is_some_and(|(root, _)| self.static_address_root(root)) {
                    return Err(type_error(span,
                        format!("initializer is not a valid integer constant expression: {}",
                            strict_failure.unwrap_or(why))));
                }
            }
        } else if matches!(ty, CType::Floating(_)) {
            if let Err(why) = const_eval::evaluate_arithmetic_as(expression, ty, self.target) {
                return Err(type_error(span,
                    format!("initializer is not a constant expression: {why}")));
            }
        } else if matches!(ty, CType::Struct { .. } | CType::Union { .. })
            && ty.same_type(expression.ty.unqualified())
        {
            return Err(type_error(span,
                "initializer is not a constant expression"));
        } else if matches!(ty, CType::Pointer(_)) {
            // A checked C null pointer initializer is commonly represented
            // as a conversion from an integer constant expression (including
            // explicit (void*)0 or nested pointer casts). Do not ask the
            // integer evaluator to interpret the pointer-typed conversion.
            let mut constant = expression;
            while let CheckedExprKind::Convert(inner) = &constant.kind {
                constant = inner;
            }
            let null = constant.ty.is_integer()
                && const_eval::evaluate(constant, self.target) == Ok(0);
            let address = const_eval::static_address(expression, self.target)
                .is_some_and(|(root, _)| self.static_address_root(root));
            // Keep the existing diagnostic for a directly incompatible
            // string literal initializer; ordinary assignment checks handle
            // all other pointer type constraints.
            let incompatible_string = matches!(original, Expr::StringLiteral(_))
                && !matches!(ty, CType::Pointer(element)
                    if matches!(element.unqualified(), CType::Integer { rank: IntRank::Char, .. } | CType::Void));
            if (!null && !address) || incompatible_string {
                return Err(type_error(span, "pointer initializer requires a null constant or address of global symbol"));
            }
        }
        Ok(())
    }

    fn convert(&self, expr: CheckedExpr, ty: &CType) -> CheckedExpr {
        let expr = expr.rvalue();
        if &expr.ty == ty || (expr.ty.same_type(ty) &&
            matches!(ty, CType::Struct { .. } | CType::Union { .. })) {
            return expr;
        }
        let span=expr.source_span;
        CheckedExpr::value(ty.clone(), CheckedExprKind::Convert(Box::new(expr)))
            .with_original_span(span)
    }

    /// C99 6.3.2.3p3: an integer constant expression evaluating to zero,
    /// or that expression cast to exactly unqualified void*, is a null
    /// pointer constant. An ordinary void* expression, (void*)nonzero, or
    /// qualified pointed-to void such as (const void*)0 is NOT a null
    /// pointer constant; such pointers obey ordinary pointee compatibility.
    fn is_null_pointer_constant(expr: &CheckedExpr, target: Target) -> bool {
        if expr.ty.is_integer() {
            return const_eval::evaluate(expr, target) == Ok(0);
        }
        match (&expr.ty, &expr.kind) {
            (CType::Pointer(pointee), CheckedExprKind::Convert(inner))
                if pointee.as_ref() == &CType::Void && inner.ty.is_integer() =>
                const_eval::evaluate(inner, target) == Ok(0),
            _ => false,
        }
    }

    /// Shared implicit signedness conversion diagnostic. Explicit casts use
    /// convert() directly and do not enter this path.
    fn warn_implicit_sign_conversion(
        &self, expr: &CheckedExpr, value_ty: &CType, span: Span,
    ) {
        // Do not walk a potentially large constant expression when the
        // diagnostic group is disabled. The type-level check repeats this
        // policy guard for callers that already know the value.
        if !self.warning_policy.enabled("sign-conversion") { return; }
        self.warn_implicit_sign_conversion_type(
            &expr.ty, value_ty, const_eval::evaluate(expr, self.target).ok(), span);
    }

    /// Shared type-level signedness check. The result of a compound
    /// assignment is a runtime computation, not an integer constant
    /// expression, so the compound store supplies None for its value.
    fn warn_implicit_sign_conversion_type(
        &self, source_ty: &CType, dest_ty: &CType, known_value: Option<i128>,
        span: Span,
    ) {
        if !self.warning_policy.enabled("sign-conversion") { return; }
        let (CType::Integer { rank: source_rank, unsigned: source_unsigned },
             CType::Integer { rank: dest_rank, unsigned: dest_unsigned }) =
            (source_ty.unqualified(), dest_ty.unqualified())
        else { return; };
        let source_bits = self.target.bits(*source_rank);
        let dest_bits = self.target.bits(*dest_rank);
        let possibly_changes_value = source_unsigned != dest_unsigned
            && *dest_rank != IntRank::Bool
            && !(!*source_unsigned && *source_rank == IntRank::Bool)
            && !(*source_unsigned && !*dest_unsigned && dest_bits > source_bits);
        if !possibly_changes_value { return; }
        let fits = known_value.is_some_and(|value| {
            if *dest_unsigned {
                value >= 0 && value <= ((1i128 << dest_bits) - 1)
            } else {
                value >= -(1i128 << (dest_bits - 1))
                    && value < (1i128 << (dest_bits - 1))
            }
        });
        if !fits {
            self.conversion_warnings.borrow_mut().push(
                ReportedDiagnostic::warning(
                    Diagnostic::semantic(span,
                        "implicit integer signedness conversion may change value"),
                    "sign-conversion",
                )
            );
        }
    }

    /// GCC-style mixed-sign integer comparison warning. Only report when
    /// the usual arithmetic conversions make a signed operand unsigned.
    /// A wider signed common type can represent both operands safely.
    fn warn_sign_comparison(
        &self, left: &CheckedExpr, right: &CheckedExpr, common: &CType,
        span: Span,
    ) {
        if !self.warning_policy.enabled("sign-compare") { return; }
        let CType::Integer { unsigned: true, .. } = common.unqualified()
            else { return; };
        let signed_operand = match (left.ty.unqualified(), right.ty.unqualified()) {
            (CType::Integer { unsigned: false, .. },
                CType::Integer { unsigned: true, .. }) => left,
            (CType::Integer { unsigned: true, .. },
                CType::Integer { unsigned: false, .. }) => right,
            _ => return,
        };
        // GCC ignores nonnegative integer constants in these comparisons.
        if const_eval::evaluate(signed_operand, self.target)
            .is_ok_and(|value| value >= 0) {
            return;
        }
        self.conversion_warnings.borrow_mut().push(ReportedDiagnostic::warning(
            Diagnostic::semantic(span,
                "comparison between signed and unsigned integer expressions"),
            "sign-compare",
        ));
    }

    /// Warn only at implicit assignment-like conversions. The expression
    /// checker retains exact floating types; explicit casts go through
    /// convert() directly and are intentionally excluded here.
    fn warn_implicit_float_conversion(
        &self, expr: &CheckedExpr, target_ty: &CType, span: Span,
    ) {
        if !self.warning_policy.enabled("float-conversion")
            && !self.warning_policy.enabled("conversion") {
            return;
        }
        fn precision(rank: FloatRank) -> u32 {
            match rank {
                FloatRank::Float => 24,
                FloatRank::Double => 53,
                FloatRank::LongDouble => 64,
                FloatRank::Float128 => 113,
            }
        }
        // Decode using the same C literal rounding implementation as the
        // code generators. Rust's decimal f64 parser does not accept C hex
        // floats, and must not be used as a second source of truth here.
        let floating_constant = match (&expr.kind, expr.ty.unqualified()) {
            (CheckedExprKind::FloatLiteral(token), CType::Floating(FloatRank::Float)) =>
                float_literal::binary32_bits(token).ok()
                    .map(|bits| f64::from(f32::from_bits(bits))),
            (CheckedExprKind::FloatLiteral(token), CType::Floating(FloatRank::Double)) =>
                float_literal::binary64_bits(token).ok().map(f64::from_bits),
            // Do not silently claim that host f64 represents long double or
            // _Float128 literals exactly.
            _ => None,
        };
        let group = match (expr.ty.unqualified(), target_ty.unqualified()) {
            (CType::Floating(source), CType::Floating(dest))
                if precision(*source) > precision(*dest) =>
            {
                // This exactness check is reliable for ordinary double
                // constants to float. For extended precision, leave values
                // to the generic narrowing diagnostic.
                let exact = *source == FloatRank::Double
                    && *dest == FloatRank::Float
                    && floating_constant.is_some_and(|v| (v as f32) as f64 == v);
                (!exact).then_some("float-conversion")
            }
            (CType::Floating(_), CType::Integer { rank, unsigned })
                if *rank != IntRank::Bool =>
            {
                let bits = self.target.bits(*rank);
                let exact = floating_constant.is_some_and(|v| {
                    v.is_finite() && v.fract() == 0.0
                        && v.abs() <= (1u64 << 53) as f64
                        && if *unsigned {
                            v >= 0.0 && v < (1u128 << bits) as f64
                        } else {
                            v >= -(1i128 << (bits - 1)) as f64
                                && v < (1i128 << (bits - 1)) as f64
                        }
                });
                (!exact).then_some("float-conversion")
            }
            (CType::Integer { rank, unsigned }, CType::Floating(dest)) => {
                let precision = precision(*dest);
                if let Ok(value) = const_eval::evaluate(expr, self.target) {
                    let magnitude = value.unsigned_abs();
                    let exact = magnitude == 0 || {
                        let significant = 128 - magnitude.leading_zeros()
                            - magnitude.trailing_zeros();
                        significant <= precision
                    };
                    (!exact).then_some("float-conversion")
                } else {
                    let bits = u32::from(self.target.bits(*rank));
                    (bits.saturating_sub(u32::from(!*unsigned)) > precision)
                        .then_some("conversion")
                }
            }
            _ => None,
        };
        if let Some(group) = group.filter(|group| self.warning_policy.enabled(group)) {
            self.conversion_warnings.borrow_mut().push(ReportedDiagnostic::warning(
                Diagnostic::semantic(span, "implicit floating-point conversion may change value"),
                group,
            ));
        }
    }

    fn convert_for_assignment(&self, expr: CheckedExpr, ty: &CType, _original: &Expr, span: Span) -> Result<CheckedExpr, Diagnostic> {
        // The source array undergoes the standard array-to-pointer conversion
        // before checking scalar assignment compatibility.
        let mut expr = expr.rvalue();
        // A function-pointer result can retain a nominal TagRef even after
        // its definition has become complete. Compare the completed aggregate
        // type without changing the checked call expression's kind.
        if matches!(expr.ty.unqualified(), CType::TagRef { .. }) {
            expr.ty = self.complete_tag_type(expr.ty.clone(), span)?;
        }
        // Initializing a const-qualified object is permitted. Only the
        // stored value type loses top-level const; nested pointer qualifiers
        // remain intact and cannot be discarded.
        // A parameter declared using a tag reference can be completed by a
        // later definition of that tag. At the call site a by-value argument
        // must have the completed aggregate type, not the prototype's
        // earlier TagRef representation.
        let value_ty = match ty.unqualified() {
            CType::TagRef { .. } => self.complete_tag_type(ty.unqualified().clone(), span)?,
            other => other.clone(),
        };
        // A function call may produce a top-level const-qualified record
        // value, not a const lvalue. C assignment compares the unqualified
        // aggregate identity. Normalize only the value's outer type, retaining
        // the checked expression kind and every member/pointee qualifier.
        if matches!(expr.category, Category::Value)
            && matches!(expr.ty.unqualified(), CType::Struct { .. } | CType::Union { .. })
            && value_ty.same_type(expr.ty.unqualified())
        {
            expr.ty = expr.ty.unqualified().clone();
        }
        let compatible = match (&value_ty, &expr.ty) {
            (CType::Struct { .. }, CType::Struct { .. }) |
            (CType::Union { .. }, CType::Union { .. }) => value_ty.same_type(&expr.ty),
            (CType::Integer { .. }, CType::Integer { .. }) => true,
            // C99 6.3.1.2: any scalar pointer converts to _Bool by
            // comparing against null (rather than truncating an address).
            // Keep implicit pointer -> ordinary integer conversions invalid.
            (CType::Integer { rank: IntRank::Bool, .. }, CType::Pointer(_)) => true,
            // Preserve exact-rank floating values in checked code. Implicit
            // FP conversions and native emission remain separately gated.
            (CType::Floating(_), CType::Floating(_)) |
            (CType::Floating(_), CType::Integer { .. }) |
            (CType::Integer { .. }, CType::Floating(_)) => true,
            (CType::Pointer(lhs), CType::Pointer(rhs)) =>
                Self::is_null_pointer_constant(&expr, self.target)
                    || CType::compatible_pointee_assignment(lhs, rhs),
            (CType::Pointer(_), CType::Integer { .. }) =>
                Self::is_null_pointer_constant(&expr, self.target),
            _ => false,
        };
        if !compatible {
            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticIncompatibleAssignment, format!("incompatible assignment: {:?} to {:?}", expr.ty, ty)));
        }
        // Warn only for implicit integer width loss. Signedness-only
        // conversions belong to a separate -Wsign-conversion analysis.
        if self.warning_policy.enabled("conversion") {
            if let (CType::Integer { rank: src, .. },
                    CType::Integer { rank: dst, unsigned }) =
                (expr.ty.unqualified(), value_ty.unqualified())
            {
                let source_bits = self.target.bits(*src);
                let dest_bits = self.target.bits(*dst);
                if dest_bits < source_bits && *dst != IntRank::Bool {
                    // GCC does not warn for an integer constant whose value
                    // fits the destination representation.
                    let fits = const_eval::evaluate(&expr, self.target).ok()
                        .is_some_and(|value| {
                            if *unsigned {
                                value >= 0 && value <= ((1i128 << dest_bits) - 1)
                            } else {
                                value >= -(1i128 << (dest_bits - 1))
                                    && value < (1i128 << (dest_bits - 1))
                            }
                        });
                    if !fits {
                        self.conversion_warnings.borrow_mut().push(
                            ReportedDiagnostic::warning(
                                Diagnostic::semantic(span,
                                    "implicit integer conversion may change value"),
                                "conversion",
                            )
                        );
                    }
                }
            }
        }
        self.warn_implicit_sign_conversion(&expr, &value_ty, span);
        self.warn_implicit_float_conversion(&expr, &value_ty, span);
        Ok(self.convert(expr, &value_ty))
    }

    /// Form a checked pointer + integer or pointer - integer expression.
    /// Address scaling is postponed to lowering, where the pointee size is known.
    fn pointer_offset(
        &self, op: BinOp, pointer: CheckedExpr, integer: CheckedExpr, span: Span
    ) -> Result<CheckedExpr, Diagnostic> {
        let CType::Pointer(element) = &pointer.ty else {
            return Err(type_error(span, "pointer arithmetic requires a pointer"));
        };
        let complete = self.complete_tag_type(element.as_ref().clone(), span)?;
        if complete.size_bytes(self.target).is_none() && !complete.is_variable_array() {
            return Err(type_error(span, "pointer arithmetic requires a complete object type"));
        }
        let converted_pointer = CType::Pointer(Box::new(complete));
        let pointer = if pointer.ty == converted_pointer {
            pointer
        } else {
            self.convert(pointer, &converted_pointer)
        };
        if !integer.ty.is_integer() {
            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands, "pointer arithmetic requires an integer offset"));
        }
        let integer_ty = integer.integer_promotion_type(self.target);
        let integer = self.convert(integer, &integer_ty);
        Ok(CheckedExpr::value(pointer.ty.clone(), CheckedExprKind::Binary(
            op, Box::new(pointer), Box::new(integer),
        )))
    }

    /// Resolve an inline aggregate definition in an expression type-name.
    /// C99 compound literals and sizeof(type-name) may introduce new struct
    /// or union tags. Use the current tag namespace, not a copied/structural
    /// type; each anonymous definition must have a fresh nominal identity.
    /// Declared member types are recursively resolved and *completed* before
    /// layout, while pointers to the tag under construction stay nominal.
    /// Resolve a GNU member alignment minimum without changing its type.
    fn check_member_alignment(
        &mut self, alignment: Option<&mini_c_syntax::ast::MemberAlignment>,
        ty: &CType, bit_field: bool, span: Span,
    ) -> Result<u64, Diagnostic> {
        let Some(alignment) = alignment else { return Ok(1); };
        if bit_field {
            return Err(type_error(span, "aligned bit-fields are unsupported"));
        }
        let requested = self.requested_alignment(alignment, span)?;
        let natural = ty.align_bytes(self.target).ok_or_else(||
            type_error(span, "aligned member requires complete layout"))?;
        if requested > natural && requested > 8 {
            return Err(type_error(span, "over-aligned member requires backend layout support"));
        }
        Ok(requested)
    }

    /// Resolve a type-name and obtain its target alignment for both source
    /// alignment queries and declaration attributes.
    fn alignment_of_type(&mut self, source: &Type, span: Span) -> Result<u64, Diagnostic> {
        let source = self.resolve_alignof_type(source, span)?;
        let source = self.try_complete_tag_type(source)?;
        if !source.is_object()
            || (source.size_bytes(self.target).is_none() && !source.is_variable_array())
        {
            return Err(type_error(span, "alignment requires a complete object type"));
        }
        source.align_bytes(self.target).ok_or_else(||
            type_error(span, "alignment requires a complete object type"))
    }

    /// Evaluate alignment once, using the checked target layout and
    /// integer-constant evaluator shared by members and declarators.
    fn requested_alignment(
        &mut self, alignment: &mini_c_syntax::ast::MemberAlignment, span: Span,
    ) -> Result<u64, Diagnostic> {
        use mini_c_syntax::ast::MemberAlignment;
        let requested = match alignment {
            MemberAlignment::AlignOf(source) => {
                self.alignment_of_type(source, span)?
            }
            MemberAlignment::Constant(expr) => {
                let typed = self.check_expr(expr, span)?.rvalue();
                if !typed.ty.is_integer() {
                    return Err(type_error(span, "member alignment requires an integer constant"));
                }
                let value = const_eval::evaluate(&typed, self.target)
                    .map_err(|_| type_error(span, "member alignment requires an integer constant"))?;
                u64::try_from(value).map_err(|_|
                    type_error(span, "member alignment must be positive"))?
            }
        };
        if !requested.is_power_of_two() {
            return Err(type_error(span, "member alignment must be a positive power of two"));
        }
        Ok(requested)
    }

    fn check_bit_width(
        &mut self, width: &Expr, ty: &CType, unnamed: bool, span: Span,
    ) -> Result<u8, Diagnostic> {
        let max_width = match ty.unqualified() {
            CType::Integer { rank: IntRank::Bool, .. } => 1i128,
            CType::Integer { rank: IntRank::Char | IntRank::Short
                | IntRank::Int | IntRank::Long, .. } =>
                i128::from(match ty.unqualified() {
                    CType::Integer { rank, .. } => self.target.bits(*rank),
                    _ => unreachable!(),
                }),
            _ => return Err(type_error(span,
                "bit-field requires _Bool, char, short, int or long")),
        };
        let typed = self.check_expr(width, span)?.rvalue();
        if !typed.ty.is_integer() {
            return Err(type_error(span, "bit-field width must be an integer constant expression"));
        }
        let value = const_eval::evaluate(&typed, self.target)
            .map_err(|why| type_error(span, format!(
                "bit-field width requires integer constant expression: {why}")))?;
        if !(if unnamed { 0..=max_width } else { 1..=max_width }).contains(&value) {
            let is_bool = max_width == 1;
            let reason = match (is_bool, unnamed) {
                (true, true) => "unnamed _Bool bit-field width must be 0 or 1".to_owned(),
                (true, false) => "named _Bool bit-field width must be 1".to_owned(),
                (false, true) => format!(
                    "unnamed bit-field width must be between 0 and {max_width}"),
                (false, false) => format!(
                    "named bit-field width must be between 1 and {max_width}"),
            };
            return Err(type_error(span, reason));
        }
        u8::try_from(value).map_err(|_| type_error(span, "bit-field width overflow"))
    }

    /// Resolve and publish a single aggregate layout for declarations and
    /// inline type-names, preserving their distinct member-name resolution.
    fn resolve_aggregate(&mut self, ty: &Type, span: Span, type_name: bool)
        -> Result<CType, Diagnostic> {
        let (ty, alignments) = match ty {
            Type::AggregateAligned(base, alignments) => (base.as_ref(), alignments.as_slice()),
            ty => (ty, &[][..]),
        };
        let (kind, tag, members, close) = match ty {
            Type::Struct { tag, members, close } => (TagKind::Struct, tag, members, *close),
            Type::Union { tag, members, close } => (TagKind::Union, tag, members, *close),
            _ => return Err(type_error(span, "aggregate type definition required")),
        };
        let identity = if let Some(name) = tag {
            let current = self.tags.borrow().last().expect("tag scope")
                .get(name).cloned();
            if let Some(entry) = current {
                if entry.kind != kind {
                    return Err(type_error(span, format!("conflicting tag kind for '{name}'")));
                }
                if entry.complete.is_some() {
                    return Err(type_error(span, format!("redefinition of aggregate tag '{name}'")));
                }
                entry.identity
            } else {
                let identity = self.new_tag_identity();
                self.insert_tag_entry(name.clone(), TagEntry { kind, identity, complete: None });
                identity
            }
        } else { self.new_tag_identity() };
        let mut fields = Vec::with_capacity(members.len());
        for member in members {
            if member.init.is_some() || member.storage != StorageClass::Default {
                return Err(type_error(member.span, "aggregate members cannot have initializers or storage classes"));
            }
            // A member's written type can refer to a tag or typedef
            // completed earlier in this translation unit. Resolve its
            // nominal reference to that completed layout *before*
            // layout_struct/layout_union inspect its byte size and
            // alignment. Keep pointer targets nominal, so legal
            // self-referential `struct Node *next` fields do not
            // require completing the enclosing Node prematurely.
            // Truly incomplete by-value members still fail below.
            let (written, alignment) = match &member.ty {
                Type::MemberAligned(base, alignment) => (base.as_ref(), Some(alignment)),
                ty => (ty, None),
            };
            let (declared, bit_width) = match written {
                Type::BitField(base, width) => {
                    (base.as_ref(), Some(width.as_ref()))
                }
                _ => (written, None),
            };
            let resolved = if type_name {
                self.resolve_sizeof_type(declared, member.span)?
            } else { self.resolve(declared, member.span)? };
            let resolved = self.try_complete_tag_type(resolved)?;
            if resolved.is_variably_modified() {
                return Err(type_error(member.span, "aggregate member cannot have variably modified type"));
            }
            let width = bit_width.map(|width| {
                self.check_bit_width(width, &resolved, member.name.is_empty(), member.span)
            }).transpose()?;
            let minimum = self.check_member_alignment(alignment, &resolved, width.is_some(), member.span)?;
            fields.push((member.name.clone(), resolved, width, minimum));
        }
        // GCC samples the pack policy when the aggregate is completed at its
        // closing brace, not at the record's opening or first member span.
        let pack = self.pack_policy.borrow().active_at(close.hi);
        let mut complete = if kind == TagKind::Union {
            types::layout_union_with_pack(tag.clone(), fields, self.target, pack)
        } else {
            types::layout_struct_with_pack(tag.clone(), fields, self.target, pack)
        }.map_err(|reason| type_error(span, reason))?;
        // GNU aggregate alignment is a minimum. Validate every request
        // before publishing the completed tag; never silently substitute
        // an object's alignment or mutate an already-published layout.
        let natural = complete.align_bytes(self.target).expect("aggregate layout");
        let mut minimum = natural;
        for alignment in alignments {
            minimum = minimum.max(self.requested_alignment(alignment, span)?);
        }
        // A checked type describes the C object even if a particular
        // backend cannot yet allocate or pass it. Storage and ABI admission
        // must enforce their own alignment capabilities.
        match &mut complete {
            CType::Struct { identity: id, size, align, .. } |
            CType::Union { identity: id, size, align, .. } => {
                *size = types::align_up(*size, minimum)
                    .ok_or_else(|| type_error(span, "aggregate size overflow"))?;
                self.checked_object_size(*size, span)?;
                *align = minimum;
                *id = identity;
            }
            _ => unreachable!(),
        }
        if let Some(name) = tag {
            self.insert_tag_entry(name.clone(), TagEntry {
                kind, identity, complete: Some(complete.clone()),
            });
        }
        if tag.is_some() {
            self.insert_tag_definition(identity, complete.clone());
        }
        Ok(complete)
    }

    /// Type-name resolution in sizeof, casts and compound literals.
    /// References to existing tags are read-only, but an *explicit* inline
    /// struct/union definition introduces its tag in the current C scope.
    /// Enumerator definitions remain handled by declaration processing.
    /// Validate a folded constant bound consistently for declarations and
    /// type-name queries. Distinguish an extension from an invalid negative
    /// bound (including failed compile-time layout assertions).
    fn checked_constant_array_bound(&self, value: i128, bound: &Expr, span: Span) -> Result<u64, Diagnostic> {
        if value == 0 && matches!(bound.without_location(), Expr::IsoArrayBound(_)) {
            return Err(type_error(span, "array bound must be positive: zero-length array"));
        }
        if value < 0 {
            return Err(type_error(span, "array bound must be positive: negative array bound"));
        }
        let bound = u64::try_from(value)
            .map_err(|_| type_error(span, "array bound exceeds the supported range"))?;
        if bound > self.target.max_size_bytes() {
            return Err(type_error(span, "array bound exceeds target size limit"));
        }
        Ok(bound)
    }

    fn sizeof_type_expression(&mut self, ty: &Type, span: Span) -> Result<CheckedExpr, Diagnostic> {
        self.sizeof_type_expression_impl(ty, span, false)
    }

    fn sizeof_type_expression_impl(&mut self, ty: &Type, span: Span, array_element: bool) -> Result<CheckedExpr, Diagnostic> {
        let size_ty = self.size_type();
        // A variably modified array type-name needs no object allocation.
        // The size is the product of each evaluated bound and element size,
        // with ordinary checked integer conversions and arithmetic.
        // Fixed bounds are folded; nonconstant bounds retain side effects.
        if let Type::Array(element, bound) = ty {
            let bound = bound.as_ref().ok_or_else(||
                type_error(span, "sizeof requires a complete object type (not void or function)"))?;
            let count = self.check_expr(bound, span)?.rvalue();
            if !count.ty.is_integer() {
                return Err(type_error(span, "array bound requires an integer expression"));
            }
            let count = match const_eval::evaluate(&count, self.target) {
                Ok(n) => {
                    let n = self.checked_constant_array_bound(n, bound, span)?;
                    CheckedExpr::value(size_ty.clone(), CheckedExprKind::Literal(n))
                }
                Err("not an integer constant expression") => {
                    if count.ty == size_ty { count }
                    else { CheckedExpr::value(size_ty.clone(), CheckedExprKind::Convert(Box::new(count))) }
                }
                Err(reason) => return Err(type_error(span, format!("array bound requires a valid integer expression: {reason}"))),
            };
            let element_size = self.sizeof_type_expression_impl(element, span, true)?;
            if let (CheckedExprKind::Literal(a), CheckedExprKind::Literal(b)) =
                (&count.kind, &element_size.kind)
            {
                let size = a.checked_mul(*b).ok_or_else(||
                    type_error(span, "sizeof array exceeds the supported range"))?;
                let size = self.checked_object_size(size, span)?;
                return Ok(CheckedExpr::value(size_ty, CheckedExprKind::Literal(size)));
            }
            return Ok(CheckedExpr::value(size_ty,
                CheckedExprKind::Binary(BinOp::Mul, Box::new(count), Box::new(element_size))));
        }
        let operand_ty = self.resolve_sizeof_type(ty, span)?;
        let operand_ty = self.complete_tag_type(operand_ty, span)?;
        if array_element && operand_ty.has_flexible_array_member() {
            return Err(type_error(span, "array element cannot contain a flexible array member"));
        }
        self.object_size_expression(&operand_ty, span)
    }

    fn resolve_sizeof_type(&mut self, ty: &Type, span: Span) -> Result<CType, Diagnostic> {
        self.resolve_queried_type(ty, span, false)
    }

    fn resolve_alignof_type(&mut self, ty: &Type, span: Span) -> Result<CType, Diagnostic> {
        self.resolve_queried_type(ty, span, true)
    }

    fn resolve_queried_type(&mut self, ty: &Type, span: Span, allow_vla: bool)
        -> Result<CType, Diagnostic>
    {
        Ok(match ty {
            Type::AutoType => return Err(type_error(span,"__auto_type is not a type name")),
            Type::DeclarationGroup { group, ty } => {
                let cached=self.declaration_groups.borrow().get(group).cloned();
                if let Some(resolved)=cached { return Ok(resolved); }
                let resolved=self.resolve_queried_type(ty, span, allow_vla)?;
                self.insert_declaration_group(*group, resolved.clone());
                resolved
            }
            Type::Void => CType::Void,
            Type::Bool => CType::Integer { rank: IntRank::Bool, unsigned: true },
            Type::Char => CType::Integer {
                rank: IntRank::Char, unsigned: !self.target.char_is_signed,
            },
            Type::Short => CType::Integer { rank: IntRank::Short, unsigned: false },
            Type::Int => CType::int(),
            Type::Long => CType::Integer { rank: IntRank::Long, unsigned: false },
            Type::LongLong => CType::Integer { rank: IntRank::LongLong, unsigned: false },
            Type::Floating(rank) => CType::Floating(*rank),
            Type::Struct { .. } | Type::Union { .. } | Type::AggregateAligned(..) =>
                self.resolve_aggregate(ty, span, true)?,
            Type::TagRef(kind, name) => {
                // A tag type-name uses an already visible tag without
                // shadowing it. Unlike an expression operand, a first
                // struct/union occurrence in a type-name declares an
                // incomplete tag in the current scope (C11 6.7.2.3p8), so
                // pointer type-names such as sizeof(struct Future *) are
                // complete. Callers still reject incomplete objects, and
                // C11 does not allow forward enum references.
                let reference = match self.lookup_tag(*kind, name, span)? {
                    Some(identity) => CType::TagRef {
                        kind: *kind, name: name.clone(), identity,
                    },
                    None if *kind == TagKind::Enum => return Err(type_error(span,
                        format!("unknown aggregate tag '{name}' in type-name"))),
                    None => self.reference_tag(*kind, name, span)?,
                };
                self.try_complete_tag_type(reference)?
            }
            Type::Alias(name) => {
                let symbol = self.lookup(name).ok_or_else(|| type_error(span,
                    format!("unknown typedef '{name}' in type-name")))?;
                self.check_recovery_binding(symbol, span)?;
                if symbol.kind != SymbolKind::Typedef {
                    return Err(type_error(span, "type-name requires a typedef"));
                }
                symbol.ty.clone()
            }
            Type::Pointer(inner) => CType::Pointer(Box::new(
                self.resolve_queried_type(inner, span, allow_vla)?)),
            Type::Atomic(inner) => {
                let base=self.resolve_queried_type(inner, span, allow_vla)?;
                if base.is_const() || base.is_volatile() {
                    return Err(type_error(span, "_Atomic applied to a qualified type"));
                }
                self.atomic_object_type(base,span)?
            }
            Type::Qualified(inner, qualifiers) => {
                let inner = self.resolve_queried_type(inner, span, allow_vla)?;
                if qualifiers.is_restrict && !matches!(inner.unqualified(), CType::Pointer(pointee)
                    if !matches!(pointee.unqualified(), CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. })) {
                    return Err(type_error(span, "restrict requires pointer type"));
                }
                if qualifiers.is_const && matches!(inner.unqualified(),
                    CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    return Err(type_error(span, "const cannot qualify a function type"));
                }
                if qualifiers.is_volatile && matches!(inner.unqualified(),
                    CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    return Err(type_error(span, "volatile cannot qualify a function type"));
                }
                let inner = if qualifiers.is_atomic {
                    self.atomic_object_type(inner,span)?
                } else {inner};
                let inner = if qualifiers.is_const { inner.with_const() } else { inner };
                if qualifiers.is_volatile { inner.with_volatile() } else { inner }
            }
            Type::Signed(inner) | Type::Unsigned(inner) => {
                let unsigned = matches!(ty, Type::Unsigned(_));
                let CType::Integer { rank, .. } = self.resolve_queried_type(inner, span, allow_vla)? else {
                    return Err(type_error(span, "signed/unsigned requires integer type"));
                };
                CType::Integer { rank, unsigned }
            }
            Type::Array(inner, bound) => {
                let element = self.resolve_queried_type(inner, span, allow_vla)?;
                let element = self.try_complete_tag_type(element)?;
                if element.has_flexible_array_member() {
                    return Err(type_error(span, "array element cannot contain a flexible array member"));
                }
                if !element.is_object()
                    || (element.size_bytes(self.target).is_none() && !element.is_variable_array())
                {
                    return Err(type_error(span, "array element requires a complete object type"));
                }
                let Some(expr) = bound.as_deref() else {
                    return Ok(CType::Array(Box::new(element), None));
                };
                let typed = if allow_vla {
                    self.check_operator_warning_operand(expr, span, true)?
                } else {
                    self.check_expr(expr, span)?
                }.rvalue();
                if !typed.ty.is_integer() {
                    return Err(type_error(span,
                        "array bound requires an integer constant expression"));
                }
                match const_eval::evaluate(&typed, self.target) {
                    Ok(value) => {
                        let count = self.checked_constant_array_bound(value, expr, span)?;
                        self.checked_array_extent(&element, count, span)?;
                        CType::Array(Box::new(element), Some(count))
                    }
                    Err(_) if allow_vla =>
                        CType::VariableArray(Box::new(element), 0),
                    Err(why) => return Err(type_error(span, format!(
                        "array bound requires an integer constant expression: {why}"))),
                }
            }
            // Function type-names are legal inside cast and sizeof type-names
            // whenever a pointer to the function type is formed, as in
            // (Toggle *(*)(Toggle *))nth_toggle_activate. Resolve them with
            // the same result and parameter constraints as the shared
            // declarator resolution, keeping type-name tag lookup read-only.
            Type::UnprototypedFunction { result } => {
                let result = self.resolve_queried_type(result, span, allow_vla)?;
                if matches!(result.unqualified(),
                    CType::Array(..) | CType::VariableArray(..) | CType::Function { .. }
                    | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    return Err(type_error(span, "invalid function result type"));
                }
                CType::UnprototypedFunction { result: Box::new(result) }
            }
            Type::Function { result, params } | Type::VariadicFunction { result, params } => {
                let result = self.resolve_queried_type(result, span, allow_vla)?;
                if matches!(result.unqualified(), CType::Function { .. }
                    | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    return Err(type_error(span, "function cannot return a function"));
                }
                if matches!(result.unqualified(),
                    CType::Array(..) | CType::VariableArray(..)) {
                    return Err(type_error(span, "function cannot return an array"));
                }
                self.tags.borrow_mut().push(HashMap::new());
                let converted = (|| -> Result<Vec<CType>, Diagnostic> {
                    let mut converted = Vec::with_capacity(params.len());
                    for param in params {
                        let resolved = self.resolve_queried_type(param, span, allow_vla)?;
                        let ty = self.adjust_parameter(resolved);
                        if !allow_vla && ty.is_variably_modified() {
                            return Err(type_error(span,
                                "variably modified function parameter types require parameter scope resolution"));
                        }
                        if !ty.is_object() {
                            return Err(type_error(span,
                                "parameter requires a complete non-void object type"));
                        }
                        converted.push(ty);
                    }
                    Ok(converted)
                })();
                self.pop_tag_scope();
                let converted = converted?;
                if matches!(ty, Type::VariadicFunction { .. }) {
                    CType::VariadicFunction { result: Box::new(result), params: converted }
                } else {
                    CType::Function { result: Box::new(result), params: converted }
                }
            }
            _ => return Err(type_error(span,
                "unsupported type-name in sizeof, cast or compound literal")),
        })
    }

    /// Check the exact scalar representation shared by operations and queries.
    fn atomic_object_layout(&self, pointee:&CType, name:&str, span:Span)->Result<(u8,u8),Diagnostic> {
        let width=match pointee.unqualified() {
            CType::Integer{rank,..}=>self.target.bits(*rank),
            CType::Pointer(inner) if !matches!(inner.unqualified(),
                CType::Function{..}|CType::VariadicFunction{..}|CType::UnprototypedFunction{..})=>self.target.pointer_bits,
            _=>return Err(type_error(span,format!(
                "{} requires an integer object or data pointer object",name))),
        };
        let bytes = u8::try_from(width / 8)
            .map_err(|_| type_error(span, "unsupported atomic scalar width"))?;
        let alignment = pointee.align_bytes(self.target)
            .and_then(|align| u8::try_from(align).ok())
            .ok_or_else(|| type_error(span, "unsupported atomic scalar alignment"))?;
        if !matches!(width, 8 | 16 | 32 | 64) ||
            alignment < bytes || !alignment.is_power_of_two()
        {
            return Err(type_error(span, "atomic object requires a naturally aligned 8/16/32/64-bit scalar"));
        }
        Ok((bytes,alignment))
    }

    /// Preserve a checked query as a native-only builtin until the target adapter
    /// evaluates its pointer argument and supplies the capability result.
    fn check_atomic_lock_free(&mut self, arg:&Expr, span:Span)->Result<CheckedExpr,Diagnostic> {
        let address=self.check_expr(arg,arg.location().unwrap_or(span))?.rvalue();
        let CType::Pointer(pointee)=&address.ty else {
            return Err(type_error(span,"atomic_is_lock_free requires pointer to atomic object"));
        };
        if !pointee.is_atomic() {
            return Err(type_error(span,"atomic_is_lock_free requires pointer to atomic object"));
        }
        let (bytes,alignment)=self.atomic_object_layout(pointee,"atomic_is_lock_free",span)?;
        Ok(CheckedExpr::value(CType::Integer{rank:IntRank::Bool,unsigned:true},
            CheckedExprKind::BuiltinAtomic(Box::new(CheckedAtomicBuiltin {
                builtin:builtins::BuiltinId::AtomicIsLockFree,operands:vec![address],
                bytes,alignment,success_order:0,failure_order:None,weak:false,
            }))))
    }

    /// Variadic builtins are valid only in a variadic definition with at least
    /// one named parameter; the checked signature is installed for its body.
    fn check_variadic_builtin_context(&self, span: Span, name: &str)
        -> Result<(), Diagnostic>
    {
        let allowed = matches!(&self.current_signature,
            Some(CType::VariadicFunction { params, .. }) if !params.is_empty());
        if !allowed {
            return Err(Diagnostic::coded(span,
                DiagnosticCode::SemanticInvalidOperatorOperands,
                format!("{name} requires a variadic function definition with at least one named parameter")));
        }
        Ok(())
    }

    /// Normalize a va_list operand to an rvalue pointer to the compiler's
    /// nominal `__va_list_tag` struct. Passing a caller-owned list to an
    /// ordinary helper that invokes va_arg/va_end/va_copy is valid outside a
    /// variadic definition; only va_start requires the current variadic frame.
    fn check_va_list_operand(&mut self, arg: &Expr, span: Span, name: &str)
        -> Result<CheckedExpr, Diagnostic>
    {
        let at = arg.location().unwrap_or(span);
        let checked = self.check_expr(arg, at)?.rvalue();
        let is_va_list = matches!(checked.ty.unqualified(), CType::Pointer(inner)
            if matches!(inner.unqualified(), CType::Struct { identity, tag: Some(tag), .. }
                if *identity == u64::MAX && tag.as_str() == "__va_list_tag"));
        if !is_va_list {
            return Err(type_error(at,
                format!("{name} requires a __builtin_va_list argument")));
        }
        Ok(checked)
    }

    /// A single checked source entry point for all GNU atomic builtin spellings.
    /// This produces a typed operation plan but never a generic C Call. Target
    /// code generation remains gated until true atomic lowering is available.
    fn check_atomic_builtin(
        &mut self, spec: &builtins::BuiltinSpec, args: &[Expr], span: Span,
    ) -> Result<CheckedExpr, Diagnostic> {
        use builtins::BuiltinId as A;
        let (success, success_eval) = self.atomic_memory_order_arg(
            &args[spec.memory_order_argument.expect("atomic builtin has order")], span)?;
        let failure_arg = spec.failure_order_argument.map(|index|
            self.atomic_memory_order_arg(&args[index], span)
        ).transpose()?;
        let failure = failure_arg.as_ref().and_then(|(order,_)|*order);
        // Constant arguments must admit at least one valid order combination.
        // If any order is dynamic, strengthen both CAS orders together.
        let valid = (0..=5).any(|s| success.is_none_or(|v|v==s) &&
            if failure_arg.is_some() {
                (0..=5).any(|f| failure.is_none_or(|v|v==f)
                    && builtins::valid_atomic_orders(spec.id,s,Some(f)))
            } else {
                builtins::valid_atomic_orders(spec.id,s,None)
            });
        if !valid {
            return Err(type_error(span, format!(
                "{} has an invalid C11 success/failure memory-order combination", spec.name)));
        }
        let failure_eval=failure_arg.and_then(|(_,eval)|eval);
        let dynamic=success_eval.is_some() || failure_eval.is_some();
        let success=if dynamic {5} else {success.expect("constant order")};
        let failure=spec.failure_order_argument.map(|_|if dynamic {5} else {failure.expect("constant failure order")});
        let (weak, weak_eval) = if let Some(index) = spec.weak_argument {
            self.atomic_compare_exchange_weak_arg(&args[index], span)?
        } else {
            (false, None)
        };
        let by_address=matches!(spec.name,"__atomic_load"|"__atomic_store"|
            "__atomic_exchange"|"__atomic_compare_exchange");
        let mut output=None;
        let mut operands = Vec::new();
        let (result_ty, bytes, alignment) =
            if matches!(spec.id, A::AtomicThreadFence | A::AtomicSignalFence) {
                (CType::Void, 0, 0)
            } else {
                let address = self.check_expr(&args[0],
                    args[0].location().unwrap_or(span))?.rvalue();
                let CType::Pointer(pointee) = &address.ty else {
                    return Err(type_error(span, format!(
                        "{} requires a pointer to a scalar object", spec.name)));
                };
                let pointer=matches!(pointee.unqualified(),CType::Pointer(_));
                let (bytes,alignment)=if spec.id==A::AtomicCompareExchangeN && !by_address
                    && pointee.is_atomic()
                    && matches!(pointee.unqualified(), CType::Struct { .. } | CType::Union { .. })
                    && !pointee.unqualified().contains_atomic()
                    && pointee.size_bytes(self.target) == Some(16)
                {
                    let align=pointee.align_bytes(self.target)
                        .and_then(|a| u8::try_from(a).ok())
                        .filter(|a| a.is_power_of_two())
                        .ok_or_else(|| type_error(span, "unsupported atomic aggregate alignment"))?;
                    (16, align)
                } else {
                    self.atomic_object_layout(pointee,spec.name,span)?
                };
                if pointer && matches!(spec.id,A::AtomicFetchAnd|A::AtomicFetchOr|A::AtomicFetchXor) {
                    return Err(type_error(span,"atomic bitwise fetch requires an integer object"));
                }
                if spec.id != A::AtomicLoadN && pointee.is_const() {
                    return Err(type_error(span, format!(
                        "{} requires a writable scalar object", spec.name)));
                }
                let value_ty = pointee.unqualified().clone();
                operands.push(address);
                let result_ty = match spec.id {
                    A::AtomicLoadN => {
                        if by_address {
                            output=Some(self.atomic_address_operand(&args[1],&value_ty,true,span)?);
                        }
                        value_ty
                    },
                    A::AtomicStoreN | A::AtomicExchangeN |
                    A::AtomicFetchAdd | A::AtomicFetchSub |
                    A::AtomicFetchAnd | A::AtomicFetchOr | A::AtomicFetchXor => {
                        let argument = &args[1];
                        let checked = if by_address {
                            self.atomic_address_operand(argument,&value_ty,false,span)?.rvalue()
                        } else {
                            self.check_expr(argument,argument.location().unwrap_or(span))?
                        };
                        if by_address && spec.id==A::AtomicExchangeN {
                            output=Some(self.atomic_address_operand(&args[2],&value_ty,true,span)?);
                        }
                        // GNU pointer fetch arithmetic adds raw bytes, unlike
                        // ordinary C pointer arithmetic. Convert the offset
                        // to an integer of the target pointer width.
                        let operand_ty=if pointer && matches!(spec.id,A::AtomicFetchAdd|A::AtomicFetchSub) {
                            if !checked.ty.is_integer() {
                                return Err(type_error(span,"atomic pointer fetch requires integer byte offset"));
                            }
                            let rank=if self.target.pointer_bits==self.target.long_bits {IntRank::Long}
                                else if self.target.pointer_bits==self.target.int_bits {IntRank::Int}
                                else {IntRank::LongLong};
                            CType::Integer{rank,unsigned:true}
                        } else {value_ty.clone()};
                        let mut operand=self.convert_for_assignment(
                            checked, &operand_ty, argument, argument.location().unwrap_or(span))?;
                        // The standard C11 header supplies element offsets.
                        // Scale in checked C expression lowering, then use
                        // exactly the same raw fetch operation as GNU.
                        if pointer && matches!(spec.name,"__atomic_c11_fetch_add"|"__atomic_c11_fetch_sub") {
                            let CType::Pointer(element)=value_ty.unqualified() else {unreachable!()};
                            let element=self.complete_tag_type(element.as_ref().clone(),span)?;
                            let bytes=element.size_bytes(self.target).filter(|n|*n!=0)
                                .ok_or_else(||type_error(span,"C11 pointer fetch requires complete fixed-size element type"))?;
                            let scale=CheckedExpr::value(operand_ty.clone(),CheckedExprKind::Literal(bytes));
                            operand=CheckedExpr::value(operand_ty.clone(),
                                CheckedExprKind::Binary(BinOp::Mul,Box::new(operand),Box::new(scale)));
                        }
                        operands.push(operand);
                        if spec.id == A::AtomicStoreN { CType::Void } else { value_ty }
                    }
                    A::AtomicCompareExchangeN => {
                        // GNU CAS passes expected by reference. The conditional
                        // failure writeback is observable even when Bool unused.
                        let expected = self.check_expr(&args[1],
                            args[1].location().unwrap_or(span))?.rvalue();
                        let CType::Pointer(expected_pointee) = &expected.ty else {
                            return Err(type_error(span,
                                "atomic compare-exchange expected argument must be a pointer"));
                        };
                        if expected_pointee.is_const() ||
                            !expected_pointee.unqualified().same_type(&value_ty)
                        {
                            return Err(type_error(span,
                                "atomic compare-exchange expected pointer requires matching writable scalar type"));
                        }
                        operands.push(expected);
                        let argument = &args[2];
                        let checked = if by_address {
                            self.atomic_address_operand(argument,&value_ty,false,span)?.rvalue()
                        } else {
                            self.check_expr(argument,argument.location().unwrap_or(span))?
                        };
                        operands.push(self.convert_for_assignment(
                            checked, &value_ty, argument, argument.location().unwrap_or(span))?);
                        CType::Integer { rank: IntRank::Bool, unsigned: true }
                    }
                    _ => unreachable!("fences handled above; CTZ is separately checked"),
                };
                (result_ty, bytes, alignment)
            };
        let atomic=CheckedExpr::value(result_ty,
            CheckedExprKind::BuiltinAtomic(Box::new(CheckedAtomicBuiltin {
                builtin: spec.id, operands, bytes, alignment,
                success_order: success, failure_order: failure, weak,
            })));
        // Normalize the ordinary output buffer without new atomic IR.
        let mut result=if let Some(destination)=output {
            let assigned=CheckedExpr::value(atomic.ty.clone(),
                CheckedExprKind::Assign(Box::new(destination),Box::new(atomic)));
            CheckedExpr::value(CType::Void,CheckedExprKind::Convert(Box::new(assigned)))
        } else { atomic };
        // C argument evaluation order is unspecified. Evaluate dynamic order
        // arguments once before the operation, preserving their side effects
        // without adding runtime order operands to the shared atomic IR.
        for eval in [failure_eval, success_eval, weak_eval].into_iter().flatten() {
            result=CheckedExpr::value(result.ty.clone(),
                CheckedExprKind::Comma(Box::new(eval),Box::new(result)));
        }
        Ok(result)
    }

    /// Check a by-address GNU atomic value buffer as ordinary scalar storage.
    /// Preserve volatile access and prohibit hidden atomic buffer accesses.
    fn atomic_address_operand(
        &mut self, expr:&Expr, value_ty:&CType, writable:bool, span:Span,
    )->Result<CheckedExpr,Diagnostic> {
        let at=expr.location().unwrap_or(span);
        let pointer=self.check_expr(expr,at)?.rvalue();
        let CType::Pointer(pointee)=&pointer.ty else {
            return Err(type_error(at,"GNU atomic value buffer requires a pointer"));
        };
        if pointee.is_atomic() || !pointee.unqualified().same_type(value_ty)
            || (writable && pointee.is_const()) {
            return Err(type_error(at,"GNU atomic value buffer requires matching ordinary scalar storage"));
        }
        let ty=pointee.as_ref().clone();
        Ok(CheckedExpr {ty, category:Category::LValue,
            kind:CheckedExprKind::Unary(UnOp::Deref,Box::new(pointer)),
            source_span:Some(at)})
    }

    /// Return a validated constant order or a checked runtime expression.
    fn atomic_memory_order_arg(&mut self, expr:&Expr, span:Span)
        ->Result<(Option<u8>,Option<CheckedExpr>),Diagnostic> {
        let at=expr.location().unwrap_or(span);
        let checked=self.check_expr(expr,at)?.rvalue();
        if !checked.ty.is_integer() {
            return Err(type_error(at,"atomic memory order requires an integer expression"));
        }
        match const_eval::evaluate(&checked,self.target) {
            Ok(value)=>Ok((Some(u8::try_from(value).map_err(|_|type_error(at,
                "atomic memory order is outside the supported constant range"))?),None)),
            Err("not an integer constant expression")=>Ok((None,Some(checked))),
            Err(reason)=>Err(type_error(at,format!("invalid atomic memory order: {reason}"))),
        }
    }

    /// Check a compare-exchange weak flag as an ordinary C scalar converted
    /// to `_Bool`. Constant values collapse to a static weak/strong choice;
    /// a runtime expression is evaluated once and implemented as a strong
    /// compare, which is a legal implementation of a weak compare-exchange.
    fn atomic_compare_exchange_weak_arg(
        &mut self, expr: &Expr, span: Span,
    ) -> Result<(bool, Option<CheckedExpr>), Diagnostic> {
        let actual_span = expr.location().unwrap_or(span);
        let checked = self.check_expr(expr, actual_span)?.rvalue();
        if !checked.ty.is_scalar() {
            return Err(type_error(actual_span,
                "atomic weak compare-exchange flag requires a scalar expression"));
        }
        let boolean = CType::Integer { rank: IntRank::Bool, unsigned: true };
        let converted = self.convert(checked, &boolean);
        match const_eval::evaluate(&converted, self.target) {
            Ok(value) => Ok((value != 0, None)),
            Err("not an integer constant expression") => Ok((false, Some(converted))),
            Err(reason) => Err(type_error(actual_span,
                format!("invalid atomic weak compare-exchange flag: {reason}"))),
        }
    }

    /// Only structured, fall-through statements are admitted in the first
    /// executable slice. The function-label prepass does not traverse
    /// expressions, so never admit a label or nonlocal transfer here.
    fn statement_expression_structured(stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Block(stmts) => stmts.iter().all(Self::statement_expression_structured),
            Stmt::Decl(decl) => matches!(decl.storage, StorageClass::Default | StorageClass::Register),
            Stmt::DeclGroup(decls) => decls.iter().all(|decl|
                matches!(decl.storage, StorageClass::Default | StorageClass::Register)),
            Stmt::Typedef(_) | Stmt::Tag(_) | Stmt::StaticAssert(_) | Stmt::Expr(_) => true,
            Stmt::If { then, otherwise, .. } => Self::statement_expression_structured(then)
                && otherwise.as_ref().is_none_or(|s| Self::statement_expression_structured(s)),
            Stmt::While { body, .. } | Stmt::DoWhile { body, .. } =>
                Self::statement_expression_structured(body),
            Stmt::For { init, body, .. } =>
                init.as_ref().is_none_or(|s| Self::statement_expression_structured(s))
                && Self::statement_expression_structured(body),
            _ => false,
        }
    }

    fn check_statement_expression(&mut self, statements: &[Stmt], span: Span) -> Result<CheckedExpr, Diagnostic> {
        if self.result_ty.is_none() {
            return Err(type_error(span, "GNU statement expression requires function scope"));
        }
        if self.capturing_vla_bounds.is_some() {
            return Err(type_error(span, "GNU statement expression inside a declarator bound is unsupported"));
        }
        if !statements.iter().all(Self::statement_expression_structured) {
            return Err(type_error(span, "GNU statement expression contains unsupported control transfer or storage"));
        }
        // Reuse ordinary declaration checking, tags, identifier and warning
        // scopes. The result is checked before these scopes are popped.
        let vm_region = self.vm_scopes.current();
        self.locals.push(HashMap::new());
        self.push_warning_scope();
        self.tags.borrow_mut().push(HashMap::new());
        let checked = (|| {
            let (prefix, result) = match statements.split_last() {
                Some((Stmt::Expr(Some(expr)), prefix)) => (prefix, Some(expr)),
                _ => (statements, None),
            };
            let mut checked = Vec::with_capacity(prefix.len());
            for stmt in prefix {
                checked.push(self.check_stmt(stmt, span)?);
            }
            let result = result.map(|expr| self.check_expr(expr, span).map(CheckedExpr::rvalue))
                .transpose()?;
            let ty = result.as_ref().map_or(CType::Void, |e| e.ty.clone());
            if ty != CType::Void && !ty.is_scalar() {
                return Err(type_error(span, "GNU statement expression aggregate result is unsupported"));
            }
            Ok(CheckedExpr::value(ty, CheckedExprKind::StatementExpression {
                statements: checked, result: result.map(Box::new),
            }))
        })();
        self.pop_tag_scope();
        self.pop_warning_scope();
        self.locals.pop();
        self.vm_scopes.leave_scope(vm_region);
        checked
    }

    /// Resolve reserved compiler builtin spellings before ordinary C lookup.
    /// The caller gates on `builtins::reserved_name`, so ordinary named calls
    /// never enter this path or inspect builtin registries.
    fn check_reserved_builtin_call(
        &mut self,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> Result<Option<CheckedExpr>, Diagnostic> {
        #[cfg(test)]
        {
            self.builtin_dispatch_entries += 1;
        }
        if let Some((op, fixed)) = builtins::overflow_builtin(name) {
            return self.check_overflow_builtin(op, fixed, args, span).map(Some);
        }
        if let Some(spec) = builtins::runtime::lookup_runtime_builtin(name) {
            if args.len() != spec.parameters.len() {
                return Err(Diagnostic::coded(span,
                    DiagnosticCode::SemanticWrongArgumentCount,
                    format!("{name} expects exactly {} arguments", spec.parameters.len())));
            }
            let params: Vec<_> = spec.parameters.iter().map(|param| match param {
                builtins::runtime::RuntimeParameter::SignedInt => CType::int(),
            }).collect();
            let mut checked_args = Vec::with_capacity(args.len());
            for (arg, ty) in args.iter().zip(&params) {
                let at = arg.location().unwrap_or(span);
                let typed = self.check_expr(arg, at)?;
                checked_args.push(self.convert_for_assignment(typed, ty, arg, at)?);
            }
            let callee = CheckedExpr {
                ty: CType::Function { result: Box::new(CType::Void), params },
                category: Category::Function,
                kind: CheckedExprKind::Name(format!(".mini_c_runtime.{}", spec.source_name)),
                source_span: Some(span),
            };
            return Ok(Some(CheckedExpr::value(CType::Void,
                CheckedExprKind::Call(Box::new(callee), checked_args))));
        }
        if let Some(spec) = builtins::lookup(name) {
            if matches!(spec.lowering, builtins::LoweringClass::AtomicIrRequired
                | builtins::LoweringClass::AtomicCapabilityQuery
                | builtins::LoweringClass::FloatNan
                | builtins::LoweringClass::FloatClassify
                | builtins::LoweringClass::VarArgsIrRequired
                | builtins::LoweringClass::NoReturnIrRequired)
                || self.lookup(name).is_none()
            {
                // C23 `__builtin_c23_va_start` admits the list
                // operand alone or with the optional unevaluated
                // last-parameter operand; every other builtin
                // keeps its exact registered arity.
                if spec.id == builtins::BuiltinId::BuiltinC23VaStart {
                    if !(1..=spec.argument_count).contains(&args.len()) {
                        return Err(Diagnostic::coded(span,
                            DiagnosticCode::SemanticWrongArgumentCount,
                            format!("{name} expects one or two arguments")));
                    }
                } else if args.len() != spec.argument_count {
                    return Err(Diagnostic::coded(span,
                        DiagnosticCode::SemanticWrongArgumentCount,
                        if spec.argument_count == 1 {
                            format!("{name} expects exactly one argument")
                        } else {
                            format!("{name} expects exactly {} arguments", spec.argument_count)
                        }));
                }
                match spec.id {
                    builtins::BuiltinId::AtomicIsLockFree =>
                        return self.check_atomic_lock_free(&args[0],span).map(Some),
                    builtins::BuiltinId::IsInfSign => {
                        let arg=&args[0];
                        let at=arg.location().unwrap_or(span);
                        let checked=self.check_expr(arg,at)?.rvalue();
                        if !matches!(checked.ty.unqualified(),
                            CType::Floating(mini_c_syntax::ast::FloatRank::Float |
                                            mini_c_syntax::ast::FloatRank::Double))
                        {
                            return Err(type_error(at,
                                "__builtin_isinf_sign requires a float or double argument"));
                        }
                        return Ok(Some(CheckedExpr::value(CType::int(),
                            CheckedExprKind::BuiltinIsInfSign(Box::new(checked)))));
                    }
                    builtins::BuiltinId::IsNan => {
                        let arg=&args[0];
                        let at=arg.location().unwrap_or(span);
                        let checked=self.check_expr(arg,at)?.rvalue();
                        if !matches!(checked.ty.unqualified(),
                            CType::Floating(mini_c_syntax::ast::FloatRank::Float |
                                            mini_c_syntax::ast::FloatRank::Double))
                        {
                            return Err(type_error(at,
                                "__builtin_isnan requires a float or double argument"));
                        }
                        return Ok(Some(CheckedExpr::value(CType::int(),
                            CheckedExprKind::BuiltinIsNan(Box::new(checked)))));
                    }
                    builtins::BuiltinId::Nan(bits) => {
                        let arg=&args[0];
                        if !matches!(arg.without_location(), Expr::StringLiteral(bytes) if bytes.as_slice()==[0]) {
                            return Err(type_error(arg.location().unwrap_or(span),
                                format!("{name} requires an empty string-literal NaN payload")));
                        }
                        let rank=if bits==32 {
                            mini_c_syntax::ast::FloatRank::Float
                        } else {
                            mini_c_syntax::ast::FloatRank::Double
                        };
                        return Ok(Some(CheckedExpr::value(CType::Floating(rank),
                            CheckedExprKind::FloatLiteral("NaN".to_owned()))));
                    }
                    builtins::BuiltinId::Ctz32 => {
                        let argument = &args[0];
                        let argument_span = argument.location().unwrap_or(span);
                        let typed = self.check_expr(argument, argument_span)?.rvalue();
                        if !typed.ty.is_integer() {
                            return Err(Diagnostic::coded(argument_span,
                                DiagnosticCode::SemanticInvalidOperatorOperands,
                                "__builtin_ctz requires an integer argument"));
                        }
                        // The backend already implements this
                        // single-evaluation unsigned-int builtin.
                        let uint = CType::Integer {
                            rank: IntRank::Int, unsigned: true,
                        };
                        let argument = self.convert(typed, &uint);
                        return Ok(Some(CheckedExpr::value(CType::int(),
                            CheckedExprKind::BuiltinCtz(Box::new(argument)))));
                    }
                    builtins::BuiltinId::BitCount(kind,rank) => {
                        let argument=&args[0];
                        let at=argument.location().unwrap_or(span);
                        let typed=self.check_expr(argument,at)?.rvalue();
                        if !typed.ty.is_integer() {
                            return Err(type_error(at,format!("{name} requires an integer argument")));
                        }
                        let argument=self.convert(typed,&CType::Integer{rank,unsigned:true});
                        return Ok(Some(CheckedExpr::value(CType::int(),CheckedExprKind::BuiltinBitCount(kind,Box::new(argument)))));
                    }
                    builtins::BuiltinId::ByteSwap(bits) => {
                        let argument = &args[0];
                        let at = argument.location().unwrap_or(span);
                        let typed = self.check_expr(argument, at)?.rvalue();
                        if !typed.ty.is_integer() {
                            return Err(type_error(at, format!("{name} requires an integer argument")));
                        }
                        let rank = [IntRank::Short,IntRank::Int,IntRank::Long,IntRank::LongLong]
                            .into_iter().find(|&rank| self.target.bits(rank)==u16::from(bits))
                            .ok_or_else(||type_error(at,format!("{name} requires exact unsigned {bits}-bit type")))?;
                        let ty=CType::Integer{rank,unsigned:true};
                        let argument=self.convert(typed,&ty);
                        return Ok(Some(CheckedExpr::value(ty,CheckedExprKind::BuiltinByteSwap(bits,Box::new(argument)))));
                    }
                    builtins::BuiltinId::BuiltinVaStart => {
                        self.check_variadic_builtin_context(span, "__builtin_va_start")?;
                        let list = self.check_va_list_operand(&args[0], span,
                            "__builtin_va_start")?;
                        // GNU C requires the last named parameter here,
                        // but it is checked as an unevaluated operand.
                        self.check_expr(&args[1],
                            args[1].location().unwrap_or(span))?;
                        return Ok(Some(CheckedExpr::value(CType::Void,
                            CheckedExprKind::BuiltinVaStart(Box::new(list)))));
                    }
                    builtins::BuiltinId::BuiltinC23VaStart => {
                        self.check_variadic_builtin_context(span, name)?;
                        // C23 `va_start` (GCC 15 `<stdarg.h>` spelling
                        // `__builtin_c23_va_start`): the list operand
                        // goes through the same canonical checks as
                        // the GNU builtin, and the optional second
                        // source argument remains an unevaluated
                        // operand that is checked only when present.
                        let list = self.check_va_list_operand(&args[0], span,
                            name)?;
                        if args.len() == 2 {
                            self.check_expr(&args[1],
                                args[1].location().unwrap_or(span))?;
                        }
                        return Ok(Some(CheckedExpr::value(CType::Void,
                            CheckedExprKind::BuiltinVaStart(Box::new(list)))));
                    }
                    builtins::BuiltinId::BuiltinVaEnd => {
                        let list = self.check_va_list_operand(&args[0], span,
                            "__builtin_va_end")?;
                        return Ok(Some(CheckedExpr::value(CType::Void,
                            CheckedExprKind::BuiltinVaEnd(Box::new(list)))));
                    }
                    builtins::BuiltinId::BuiltinVaCopy => {
                        let dest = self.check_va_list_operand(&args[0], span,
                            "__builtin_va_copy")?;
                        let src = self.check_va_list_operand(&args[1], span,
                            "__builtin_va_copy")?;
                        return Ok(Some(CheckedExpr::value(CType::Void,
                            CheckedExprKind::BuiltinVaCopy {
                                dest: Box::new(dest), src: Box::new(src),
                            })));
                    }
                    builtins::BuiltinId::Unreachable => {
                        return Ok(Some(CheckedExpr::value(CType::Void,
                            CheckedExprKind::BuiltinUnreachable)));
                    }
                    builtins::BuiltinId::BitManip(kind,bits) => {
                        let rank=[IntRank::Int,IntRank::Long,IntRank::LongLong]
                            .into_iter().find(|&rank| self.target.bits(rank)==u16::from(bits))
                            .ok_or_else(||type_error(span,format!("{name} requires an exact {bits}-bit integer type")))?;
                        let ty=CType::Integer{rank,unsigned:true};
                        let mut checked=Vec::with_capacity(args.len());
                        for argument in args {
                            let at=argument.location().unwrap_or(span);
                            let value=self.check_expr(argument,at)?.rvalue();
                            if !value.ty.is_integer() {
                                return Err(type_error(at,format!("{name} requires integer arguments")));
                            }
                            checked.push(self.convert(value,&ty));
                        }
                        return Ok(Some(CheckedExpr::value(ty,
                            CheckedExprKind::BuiltinBitManip(kind,bits,checked))));
                    }
                    _ => return self.check_atomic_builtin(spec, args, span).map(Some),
                }
            }
        } else if name == "__builtin_va_arg" {
            return Err(Diagnostic::coded(span,
                DiagnosticCode::SemanticInvalidOperatorOperands,
                "__builtin_va_arg requires its type-name syntax and is not an ordinary call"));
        } else if !(name.starts_with("__builtin_") && self.lookup(name).is_some_and(|symbol|
            symbol.kind == SymbolKind::Function && symbol.linkage == Linkage::Internal
            && symbol.defined)) {
            // Unknown reserved names still fail closed. A previously
            // defined internal C helper (e.g. mrustc's clz64) has a
            // checked body and is not an unresolved intrinsic.
            return Err(Diagnostic::coded(span,
                DiagnosticCode::SemanticInvalidOperatorOperands,
                format!("unsupported compiler builtin {name}; no implicit external call")));
        }
        Ok(None)
    }

    fn check_expr(&mut self, expr: &Expr, span: Span) -> Result<CheckedExpr, Diagnostic> {
        if self.expr_depth >= MAX_RECURSION_DEPTH {
            return Err(type_error(span,
                "expression nesting exceeds the supported compiler recursion limit"));
        }
        self.expr_depth += 1;
        let result = self.check_expr_transparent(expr, span);
        self.expr_depth -= 1;
        result
    }

    fn check_expr_transparent(&mut self, mut expr: &Expr, mut span: Span) -> Result<CheckedExpr, Diagnostic> {
        // Transparent location/bound wrappers must not consume a full
        // expression-checking stack frame. Track the outermost provenance
        // for success and the innermost applicable member token for errors.
        let mut outer_span = None;
        let mut member_span = None;
        loop {
            match expr {
                Expr::Located(inner, located_span) => {
                    outer_span.get_or_insert(*located_span);
                    span = *located_span;
                    if let Expr::Member(_, field, _) = inner.as_ref() {
                        member_span = Some((*located_span, field.len()));
                    }
                    expr = inner;
                }
                Expr::IsoArrayBound(bound) => expr = bound,
                _ => break,
            }
        }
        let result = if matches!(expr, Expr::Binary(..)) {
            self.check_binary_spine(expr, span)
        } else {
            self.check_expr_inner(expr, span)
        };
        result.map(|mut checked| {
            if let Some(span) = outer_span {
                checked.source_span = Some(span);
            }
            checked
        }).map_err(|mut error| {
            if let Some((located_span, field_len)) = member_span {
                if error.code == DiagnosticCode::SemanticUnknownMember
                    && error.span == located_span
                {
                    error.span = Span {
                        lo: located_span.hi.saturating_sub(field_len),
                        hi: located_span.hi,
                    };
                }
            }
            error
        })
    }

    /// Check left-associated binary trees without retaining a native stack frame
    /// per operator. Keep the existing semantic depth guard until all checked
    /// AST consumers and destruction are stack-safe.
    fn check_binary_spine(&mut self, mut expr: &Expr, mut span: Span) -> Result<CheckedExpr, Diagnostic> {
        let initial_depth = self.expr_depth;
        let result = (|| {
            let mut frames = Vec::new();
            loop {
                let mut outer_span = None;
                let original = expr;
                let original_span = span;
                loop {
                    match expr {
                        Expr::Located(inner, located_span) => {
                            outer_span.get_or_insert(*located_span);
                            span = *located_span;
                            expr = inner;
                        }
                        Expr::IsoArrayBound(inner) => expr = inner,
                        _ => break,
                    }
                }
                let Expr::Binary(op, lhs, rhs) = expr else {
                    // Preserve the normal wrapper/member diagnostic handling.
                    let mut checked = self.check_expr_transparent(original, original_span)?;
                    while let Some((op, lhs, rhs, span, outer_span)) = frames.pop() {
                        self.expr_depth -= 1;
                        checked = self.check_binary_operands(op, lhs, rhs, checked.rvalue(), span)?;
                        if let Some(span) = outer_span { checked.source_span = Some(span); }
                    }
                    return Ok(checked);
                };
                if self.expr_depth >= MAX_RECURSION_DEPTH {
                    return Err(type_error(span,
                        "expression nesting exceeds the supported compiler recursion limit"));
                }
                frames.push((op, lhs.as_ref(), rhs.as_ref(), span, outer_span));
                self.expr_depth += 1;
                expr = lhs;
            }
        })();
        self.expr_depth = initial_depth;
        result
    }

    /// Check the right operand and apply the original binary operator rules.
    #[inline(never)]
    fn check_binary_operands(&mut self, op: &BinOp, lhs: &Expr, rhs: &Expr,
        left: CheckedExpr, span: Span) -> Result<CheckedExpr, Diagnostic> {
        let skip_right = matches!(op, BinOp::And | BinOp::Or)
            && self.operator_warnings_enabled()
            && matches!((op, const_eval::evaluate(&left, self.target)),
                (BinOp::And, Ok(0)) | (BinOp::Or, Ok(1..)) | (BinOp::Or, Ok(..=-1)));
        let right = if skip_right {
            self.check_operator_warning_operand(rhs, span, true)?
        } else { self.check_expr(rhs, span)? }.rvalue();
        let logical = matches!(op, BinOp::And | BinOp::Or);
        let bitwise = matches!(op, BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor);
        let relation = matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge);
        if logical {
            if !(left.ty.is_scalar() && right.ty.is_scalar()) {
                return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands, "logical operator requires scalar operands"));
            }
            return Ok(CheckedExpr::value(CType::int(), CheckedExprKind::Binary(*op, Box::new(left), Box::new(right))));
        }
        // Equality permits compatible pointers and object-pointer/void-pointer
        // pairs; ordering requires compatible object pointer types.
        let equality = matches!(op, BinOp::Eq | BinOp::Ne);
        if relation && (matches!((&left.ty, &right.ty), (CType::Pointer(a), CType::Pointer(b))
                if (a.unqualified().composite(b.unqualified()).is_some()
                    && (equality || a.unqualified().is_object()))
                    || (equality && ((*a.unqualified() == CType::Void && b.unqualified().is_object())
                        || (*b.unqualified() == CType::Void && a.unqualified().is_object()))))
            || (equality
                && ((matches!(left.ty, CType::Pointer(_))
                     && Self::is_null_pointer_constant(&right, self.target))
                    || (matches!(right.ty, CType::Pointer(_))
                        && Self::is_null_pointer_constant(&left, self.target))))) {
            return Ok(CheckedExpr::value(CType::int(), CheckedExprKind::Binary(*op, Box::new(left), Box::new(right))));
        }
        // C99 pointer subtraction yields ptrdiff_t, not a pointer.
        // Both pointers must refer to compatible complete object
        // types; only differences within the same array (or one past
        // it) are defined at runtime. The LP64 target uses signed long
        // for ptrdiff_t. Preserve pointers in checked IR so native
        // lowering can divide the byte delta by the element size.
        if *op == BinOp::Sub {
            if let (CType::Pointer(lhs), CType::Pointer(rhs)) = (&left.ty, &right.ty) {
                let left_element = self.complete_tag_type(lhs.as_ref().clone(), span)?;
                let right_element = self.complete_tag_type(rhs.as_ref().clone(), span)?;
                if !left_element.unqualified().same_type(right_element.unqualified()) {
                    return Err(Diagnostic::coded(span,
                        DiagnosticCode::SemanticInvalidOperatorOperands,
                        "pointer subtraction requires compatible pointed-to types"));
                }
                if left_element.size_bytes(self.target).is_none() && !left_element.is_variable_array() {
                    return Err(Diagnostic::coded(span,
                        DiagnosticCode::SemanticInvalidOperatorOperands,
                        "pointer subtraction requires a complete object type"));
                }
                let left_ty = CType::Pointer(Box::new(left_element));
                let right_ty = CType::Pointer(Box::new(right_element));
                let left = self.convert(left, &left_ty);
                let right = self.convert(right, &right_ty);
                let ptrdiff = CType::Integer {
                    rank: IntRank::Long, unsigned: false,
                };
                return Ok(CheckedExpr::value(ptrdiff, CheckedExprKind::Binary(
                    BinOp::Sub, Box::new(left), Box::new(right),
                )));
            }
        }
        // Pointer + integer and pointer - integer retain pointer
        // type and scale offsets by the complete pointee's size.
        if matches!(op, BinOp::Add | BinOp::Sub) {
            if matches!(left.ty, CType::Pointer(_)) && right.ty.is_integer() {
                return self.pointer_offset(*op, left, right, span);
            }
            if *op == BinOp::Add && left.ty.is_integer()
                && matches!(right.ty, CType::Pointer(_))
            {
                return self.pointer_offset(*op, right, left, span);
            }
        }
        if matches!(op, BinOp::Shl | BinOp::Shr) {
            if !(left.ty.is_integer() && right.ty.is_integer()) {
                return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands,
                    "shift operator requires integer operands"));
            }
            // Unlike arithmetic/bitwise binary operators, shifts apply
            // integer promotion independently to each operand and
            // retain the promoted LEFT operand's type.
            let left_ty = left.integer_promotion_type(self.target);
            let right_ty = right.integer_promotion_type(self.target);
            self.warn_constant_operator(*op, &left_ty, &right, rhs.location().unwrap_or(span));
            return Ok(CheckedExpr::value(left_ty.clone(), CheckedExprKind::Binary(
                *op, Box::new(self.convert(left, &left_ty)),
                Box::new(self.convert(right, &right_ty)),
            )));
        }
        if bitwise && !(left.ty.is_integer() && right.ty.is_integer()) {
            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands,
                "bitwise operator requires integer operands"));
        }
        let common = if matches!(op, BinOp::Mod) || bitwise {
            self.target.common_integer(
                &left.integer_promotion_type(self.target),
                &right.integer_promotion_type(self.target))
        } else {
            self.target.common_arithmetic(
                &left.integer_promotion_type(self.target),
                &right.integer_promotion_type(self.target))
        }.ok_or_else(|| {
            let has_float = matches!(left.ty.unqualified(), CType::Floating(_))
                || matches!(right.ty.unqualified(), CType::Floating(_));
            Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands,
                if has_float { "operator requires compatible arithmetic operands" }
                else { "operator requires compatible integer operands" })
        })?;
        // Usual arithmetic conversions also implicitly change the
        // operand type. Diagnose sign changes on the operands, not
        // on the arithmetic result, preserving explicit-cast opt-out.
        if relation {
            self.warn_sign_comparison(&left, &right, &common, span);
        } else {
            self.warn_implicit_sign_conversion(&left, &common,
                lhs.location().unwrap_or(span));
            self.warn_implicit_sign_conversion(&right, &common,
                rhs.location().unwrap_or(span));
            // The usual arithmetic conversions apply before the
            // operation, just as for an implicit assignment. Reuse
            // the same precision and constant-fit diagnostics.
            self.warn_implicit_float_conversion(&left, &common,
                lhs.location().unwrap_or(span));
            self.warn_implicit_float_conversion(&right, &common,
                rhs.location().unwrap_or(span));
        }
        self.warn_constant_operator(*op, &common, &right, rhs.location().unwrap_or(span));
        let left = self.convert(left, &common);
        let right = self.convert(right, &common);
        let result = if relation { CType::int() } else { common };
        Ok(CheckedExpr::value(result, CheckedExprKind::Binary(*op, Box::new(left), Box::new(right))))
    }

    #[inline(never)]
    fn check_expr_inner(&mut self, expr: &Expr, span: Span) -> Result<CheckedExpr, Diagnostic> {
        match expr {
            Expr::Located(..) | Expr::IsoArrayBound(_) => unreachable!("transparent wrappers peeled"),
            Expr::StatementExpression(statements) => self.check_statement_expression(statements, span),
            Expr::Initializer(_) | Expr::Designated { .. } => Err(type_error(span,
                "brace initializer is only valid in an object declaration")),
            Expr::CompoundLiteral(type_name, initializer) => {
                if !matches!(initializer.without_location(), Expr::Initializer(_)) {
                    return Err(type_error(span,
                        "compound literal requires braced initializer list"));
                }
                // Resolve visible tags, typedefs and inline C99 struct/union
                // definitions, preserving a fresh nominal identity for each
                // anonymous type. Their member offsets use ordinary layout.
                let resolved = self.resolve_sizeof_type(type_name, span)?;
                let ty = self.complete_string_array(
                    self.try_complete_tag_type(resolved)?, Some(initializer), span)?;
                if !ty.is_object() || ty.size_bytes(self.target).is_none() {
                    return Err(type_error(span,
                        "compound literal requires a complete object type"));
                }
                let static_storage = self.result_ty.is_none();
                let value = self.check_object_initializer(initializer, &ty, span, static_storage)?;
                let kind = if static_storage {
                    // Allocate per-occurrence IDs independently of lexical
                    // scope. The prefix contains '.' and cannot collide
                    // with a valid C source identifier.
                    let id = self.next_static_compound_identity.get();
                    self.next_static_compound_identity.set(id.checked_add(1)
                        .ok_or_else(|| type_error(span, "too many static compound literals"))?);
                    CheckedExprKind::StaticCompoundLiteral {
                        symbol: format!(".Lmini_c_compound_{id}"),
                        initializer: Box::new(value),
                    }
                } else {
                    CheckedExprKind::CompoundLiteral(Box::new(value))
                };
                Ok(CheckedExpr { ty, category: Category::LValue, kind, source_span:None })
            },
            Expr::BuiltinVaArg { list, ty } => {
                let list = self.check_va_list_operand(list, span, "__builtin_va_arg")?;
                let resolved = self.resolve(ty, span)?;
                let ty = self.complete_tag_type(resolved, span)?;
                if !ty.is_object() || ty.is_array() || ty.is_variably_modified()
                    || ty.size_bytes(self.target).is_none()
                {
                    return Err(type_error(span,
                        "__builtin_va_arg requires a complete non-array object type"));
                }
                Ok(CheckedExpr::value(ty,
                    CheckedExprKind::BuiltinVaArg { list: Box::new(list) }))
            }
            Expr::StringLiteral(bytes) => {
                let len = u64::try_from(bytes.len())
                    .map_err(|_| type_error(span, "string literal exceeds target object size"))?;
                Ok(CheckedExpr {
                    ty: CType::Array(Box::new(CType::Integer {
                        rank: IntRank::Char, unsigned: !self.target.char_is_signed,
                    }), Some(len)),
                    category: Category::LValue,
                    kind: CheckedExprKind::StringLiteral(bytes.clone()),
                    source_span:None,
                })
            },
            Expr::SizeofExpr(operand) => {
                // C99 6.5.3.4: the operand is *not evaluated*. In particular
                // do not call .rvalue(), which would decay an array to pointer,
                // or evaluate side effects from function calls and ++/--.
                let typed = self.check_operator_warning_operand(operand, span, true)?;
                if matches!(typed.kind, CheckedExprKind::BitFieldMember(..)) {
                    return Err(type_error(span, "sizeof cannot be applied to a bit-field"));
                }
                let ty = self.complete_tag_type(typed.ty.clone(), span)?;
                let size = self.object_size_expression(&ty, span)?;
                if ty.is_variable_array() {
                    // A VLA operand is evaluated, unlike fixed-size sizeof.
                    // Array decay evaluates its address without loading its contents.
                    Ok(CheckedExpr::value(size.ty.clone(), CheckedExprKind::Comma(
                        Box::new(typed.rvalue()), Box::new(size))))
                } else { Ok(size) }
            }
            Expr::SizeofType(type_name) => self.sizeof_type_expression(type_name, span),
            Expr::AlignofType(type_name) => {
                let align = self.alignment_of_type(type_name, span)?;
                Ok(CheckedExpr::value(self.size_type(), CheckedExprKind::Literal(align)))
            }
            Expr::Int(number) => {
                let ty = self.target.decimal_literal(*number).ok_or_else(|| type_error(span, "decimal literal exceeds supported signed integer types"))?;
                Ok(CheckedExpr::value(ty, CheckedExprKind::Literal(*number)))
            }
            Expr::FloatLiteral(text, rank) => {
                // The frontend retains the exact token and its C rank without
                // rounding to the host f32/f64. Any native use is explicitly
                // rejected until target-format floating emission is supported.
                Ok(CheckedExpr::value(CType::Floating(*rank),
                    CheckedExprKind::FloatLiteral(text.clone())))
            }
            Expr::IntegerConstant(literal) => {
                let ty = self.target.integer_literal(*literal).ok_or_else(|| type_error(
                    span, "integer constant exceeds supported int/long type range"
                ))?;
                Ok(CheckedExpr::value(ty, CheckedExprKind::Literal(literal.value)))
            }
            Expr::Name(name) => {
                let symbol = self.lookup(name).ok_or_else(|| Diagnostic::coded(span, DiagnosticCode::SemanticUndeclaredIdentifier, format!("undeclared identifier '{name}'")))?;
                self.check_recovery_binding(symbol, span)?;
                let category = match symbol.kind {
                    SymbolKind::Typedef => return Err(type_error(span, format!("typedef name '{name}' used as expression"))),
                    SymbolKind::Enumerator => return Ok(CheckedExpr::value(
                        symbol.ty.clone(), CheckedExprKind::EnumConstant(
                            symbol.enum_value.expect("enumerator has a value")))),
                    SymbolKind::Function => Category::Function,
                    SymbolKind::Object => Category::LValue,
                };
                if symbol.linkage == Linkage::Internal {
                    self.note_inline_violation(span, ||
                        format!("inline-only definition cannot reference internal-linkage identifier '{name}'"));
                }
                self.reference_warning_binding(name);
                // Private static objects use their backing identity in
                // checked expressions; retain the source binding for lookup
                // and diagnostics. External asm aliases are still resolved
                // by the consumer's normal linkage path.
                let resolved_name = if symbol.linkage == Linkage::None {
                    symbol.local_name.as_deref().or_else(|| symbol.asm_label.as_deref()
                        .filter(|label| is_private_block_static_symbol(label)))
                        .unwrap_or(name)
                } else { name };
                Ok(CheckedExpr { ty: symbol.ty.clone(), category,
                    kind: CheckedExprKind::Name(resolved_name.to_owned()), source_span:None })
            }
            Expr::Member(base, name, arrow) => {
                let base = self.check_expr(base, span)?;
                let mut object = if *arrow {
                    let base = base.rvalue();
                    let CType::Pointer(inner) = &base.ty else {
                        return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidMemberAccess, "arrow operator requires a pointer to struct"));
                    };
                    let complete = self.complete_member_object_type(inner.as_ref().clone(), span)?;
                    if !matches!(complete.unqualified(), CType::Struct { .. } | CType::Union { .. }) {
                        return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidMemberAccess, "arrow operator requires a pointer to struct or union"));
                    }
                    CheckedExpr {
                        ty: complete,
                        category: Category::LValue,
                        kind: CheckedExprKind::Unary(UnOp::Deref, Box::new(base)),
                        source_span:None,
                    }
                } else {
                    // Any aggregate value can own a temporary result object
                    // (a call, conditional, comma or assignment). Member
                    // selection on a non-lvalue is valid C; it is the
                    // selected member that is not an lvalue.
                    if base.category != Category::LValue
                        && !matches!(base.ty.unqualified(),
                            CType::Struct { .. } | CType::Union { .. }) {
                        return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidMemberAccess, "dot operator requires a struct or union"));
                    }
                    base
                };
                if !*arrow {
                    let ty = std::mem::replace(&mut object.ty, CType::Void);
                    object.ty = self.complete_member_object_type(ty, span)?;
                }
                if object.ty.is_atomic() {
                    return Err(type_error(span, "member access of atomic aggregate is unsupported"));
                }
                let (identity, members) = match object.ty.unqualified() {
                    CType::Struct { identity, members, .. }
                    | CType::Union { identity, members, .. } => (*identity, members),
                    _ => return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidMemberAccess, "member access requires a struct or union")),
                };
                let slot = self.aggregate_member_slot(identity, members, name).ok_or_else(||
                    Diagnostic::coded(span, DiagnosticCode::SemanticUnknownMember, format!("unknown struct member '{name}'")))?;
                let field = &members[slot];
                // A member of a const aggregate is itself nonmodifiable.
                // Array member qualification applies to its element type.
                // Qualification of an aggregate lvalue propagates to its
                // members, including the array element type (C99 6.5.2.3).
                let mut field_ty = field.ty.clone();
                if object.ty.is_const() { field_ty = field_ty.with_const(); }
                if object.ty.is_volatile() { field_ty = field_ty.with_volatile(); }
                let temporary = object.category != Category::LValue;
                if temporary && field.bit_field.is_some() {
                    return Err(type_error(span, "temporary aggregate member cannot be a bit-field"));
                }
                let offset = field.offset;
                let kind = match field.bit_field {
                    Some(info) => CheckedExprKind::BitFieldMember(
                        Box::new(object), offset, info.shift, info.width),
                    None => CheckedExprKind::Member(Box::new(object), offset),
                };
                let member = CheckedExpr {
                    ty: field_ty,
                    category: if temporary { Category::Value } else { Category::LValue },
                    kind,
                    source_span:None,
                };
                if temporary {
                    Ok(CheckedExpr::value(member.ty.unqualified().clone(),
                        CheckedExprKind::Load(Box::new(member))))
                } else {
                    Ok(member)
                }
            }
            Expr::Index(base, offset) => {
                // C defines E1[E2] as *((E1) + (E2)); either operand may
                // provide the pointer, including multidimensional array decay.
                let base = self.check_expr(base, span)?.rvalue();
                let offset = self.check_expr(offset, span)?.rvalue();
                let (ptr, idx) = if matches!(base.ty, CType::Pointer(_)) {
                    (base, offset)
                } else if matches!(offset.ty, CType::Pointer(_)) {
                    (offset, base)
                } else {
                    return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidSubscript, "subscript requires pointer and integer operands"));
                };
                let added = self.pointer_offset(BinOp::Add, ptr, idx, span)?;
                let CType::Pointer(element) = &added.ty else { unreachable!() };
                Ok(CheckedExpr {
                    ty: element.as_ref().clone(),
                    category: Category::LValue,
                    kind: CheckedExprKind::Unary(UnOp::Deref, Box::new(added)),
                    source_span:None,
                })
            }
            Expr::Unary(op, inner) => {
                // C99 6.5.3.2p3: &*E is as if both operators were omitted,
                // including for null and void pointers. Check E once and
                // require a pointer, but never materialize a dereference.
                if *op == UnOp::Address {
                    if let Expr::Unary(UnOp::Deref, pointer) = inner.without_location() {
                        let value = self.check_expr(pointer, span)?.rvalue();
                        if !matches!(value.ty, CType::Pointer(_)) {
                            return Err(Diagnostic::coded(span,
                                DiagnosticCode::SemanticInvalidOperatorOperands,
                                "dereference requires a pointer"));
                        }
                        return Ok(value);
                    }
                }
                let typed = self.check_expr(inner, span)?;
                match op {
                    UnOp::Address => {
                        // The constraint applies even if the backend would
                        // otherwise spill the local to memory.
                        if let Expr::Name(name) = inner.without_location() {
                            if self.lookup(name).is_some_and(|symbol| symbol.is_register) {
                                return Err(Diagnostic::coded(span,
                                    DiagnosticCode::SemanticInvalidOperatorOperands,
                                    "cannot take address of register object"));
                            }
                        }
                        if matches!(typed.kind, CheckedExprKind::BitFieldMember(..)) {
                            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands,
                                "cannot take the address of a bit-field"));
                        }
                        if typed.category == Category::Value {
                            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands, "address-of requires an lvalue or function"));
                        }
                        let ty = CType::Pointer(Box::new(typed.ty.clone()));
                        Ok(CheckedExpr::value(ty, CheckedExprKind::Unary(*op, Box::new(typed))))
                    }
                    UnOp::Deref => {
                        // Function designators decay to pointers before unary *.
                        // This also permits (*function)(args), as required by C.
                        let typed = typed.rvalue();
                        let CType::Pointer(inner_ty) = &typed.ty else {
                            return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands, "dereference requires a pointer"));
                        };
                        let ty = self.complete_tag_type((**inner_ty).clone(), span)?;
                        let category = if matches!(ty, CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) { Category::Function } else if ty.unqualified() == &CType::Void {
                            return Err(type_error(span, "cannot dereference void pointer"));
                        } else { Category::LValue };
                        Ok(CheckedExpr { ty, category, kind: CheckedExprKind::Unary(*op, Box::new(typed)), source_span:None })
                    }
                    UnOp::Not => {
                        // Logical negation is a value context: array and
                        // function designators decay before the scalar check.
                        let typed = typed.rvalue();
                        if !typed.ty.is_scalar() { return Err(Diagnostic::coded(span, DiagnosticCode::SemanticInvalidOperatorOperands, "logical not requires scalar operand")); }
                        Ok(CheckedExpr::value(CType::int(), CheckedExprKind::Unary(*op, Box::new(typed))))
                    }
                    UnOp::Plus | UnOp::Neg | UnOp::BitNot => {
                        let floating = matches!(typed.ty.unqualified(), CType::Floating(_));
                        if !typed.ty.is_integer()
                            && !(floating && !matches!(op, UnOp::BitNot))
                        {
                            let reason = if floating {
                                "bitwise not requires integer"
                            } else {
                                "arithmetic unary operator requires integer"
                            };
                            return Err(Diagnostic::coded(span,
                                DiagnosticCode::SemanticInvalidOperatorOperands, reason));
                        }
                        let ty = if floating { typed.ty.unqualified().clone() }
                            else { typed.integer_promotion_type(self.target) };
                        Ok(CheckedExpr::value(ty.clone(), CheckedExprKind::Unary(*op, Box::new(self.convert(typed, &ty)))))
                    }
                }
            }
            Expr::Binary(..) => unreachable!("binary spine dispatched separately"),
            Expr::Conditional(condition, yes, no) => {
                let condition = self.check_condition(condition, span)?;
                // Type-check both alternatives, but only one will be executed.
                // Both are value contexts, including array/function decay.
                let known = if self.operator_warnings_enabled() {
                    const_eval::evaluate(&condition, self.target).ok()
                } else { None };
                let yes = if known == Some(0) {
                    self.check_operator_warning_operand(yes, span, true)?
                } else { self.check_expr(yes, span)? }.rvalue();
                let no = if known.is_some_and(|v| v != 0) {
                    self.check_operator_warning_operand(no, span, true)?
                } else { self.check_expr(no, span)? }.rvalue();
                let ty = if let Some(arithmetic) =
                    self.target.common_arithmetic(
                        &yes.integer_promotion_type(self.target),
                        &no.integer_promotion_type(self.target))
                {
                    arithmetic
                } else if yes.ty == CType::Void && no.ty == CType::Void {
                    CType::Void
                } else if matches!((&yes.ty, &no.ty),
                    (CType::Struct { .. }, CType::Struct { .. }) |
                    (CType::Union { .. }, CType::Union { .. }))
                    && yes.ty.same_type(&no.ty)
                {
                    yes.ty.clone()
                } else if Self::is_null_pointer_constant(&yes, self.target)
                    && matches!(no.ty, CType::Pointer(_))
                {
                    no.ty.clone()
                } else if Self::is_null_pointer_constant(&no, self.target)
                    && matches!(yes.ty, CType::Pointer(_))
                {
                    yes.ty.clone()
                } else if let (CType::Pointer(a), CType::Pointer(b)) =
                    (&yes.ty, &no.ty)
                {
                    let base_a = a.unqualified();
                    let base_b = b.unqualified();
                    let unified = if let Some(composite) = base_a.composite(base_b) {
                        composite
                    } else if (*base_a == CType::Void && base_b.is_object())
                        || (*base_b == CType::Void && base_a.is_object())
                    {
                        CType::Void
                    } else {
                        return Err(Diagnostic::coded(span,
                            DiagnosticCode::SemanticInvalidOperatorOperands,
                            "conditional operands require compatible types"));
                    };
                    // C99 conditional pointers produce the composite
                    // pointed-to type with the union of cv qualifiers.
                    let unified = if a.is_const() || b.is_const() {
                        unified.with_const()
                    } else { unified };
                    let unified = if a.is_volatile() || b.is_volatile() {
                        unified.with_volatile()
                    } else { unified };
                    let unified = if a.is_atomic() || b.is_atomic() {
                        unified.with_atomic()
                    } else { unified };
                    CType::Pointer(Box::new(unified))
                } else {
                    return Err(Diagnostic::coded(span,
                        DiagnosticCode::SemanticInvalidOperatorOperands,
                        "conditional operands require compatible types"));
                };
                let yes = self.convert(yes, &ty);
                let no = self.convert(no, &ty);
                Ok(CheckedExpr::value(ty, CheckedExprKind::Conditional(
                    Box::new(condition), Box::new(yes), Box::new(no))))
            }
            Expr::Cast(ty, operand) => {
                // Resolve every cast type-name, including named enum tag
                // references and parenthesized atomic specifiers, through
                // the shared type-name lookup. Scalar cast constraints are
                // applied below after tag completion; pointers to incomplete
                // tags remain legal because completion does not recurse into
                // pointees.
                let dest = self.resolve_sizeof_type(ty, span)?;
                let dest = self.complete_tag_type(dest, span)?;
                // C cast results are rvalues: top-level qualifiers on the
                // type name do not qualify the resulting scalar value.
                let dest = dest.unqualified().clone();
                let value = self.check_expr(operand, span)?.rvalue();
                match &dest {
                    // ISO C99 6.5.4: (void)expr accepts any object/function
                    // expression and evaluates it once; only its value is
                    // discarded. Checked Convert retains observable effects.
                    CType::Void => {},
                    CType::Integer { .. } if value.ty.is_integer()
                        || matches!(value.ty.unqualified(), CType::Floating(_)) => {},
                    CType::Floating(_) if value.ty.is_integer()
                        || matches!(value.ty.unqualified(), CType::Floating(_)) => {},
                    // C99 6.3.2.3 permits explicit pointer-to-integer casts.
                    // The resulting integer is implementation-defined; on
                    // our current LP64 target the checked IR preserves an
                    // explicit Convert, which Cranelift lowers as a same-width
                    // bit-pattern conversion (or integer truncation).
                    CType::Integer { .. } if matches!(value.ty.unqualified(), CType::Pointer(_)) => {},
                    CType::Pointer(_) if matches!(value.ty.unqualified(), CType::Pointer(_)) => {},
                    // C99 6.3.2.3p5: explicit integer-to-pointer conversions
                    // are permitted, with implementation-defined result.
                    // Keep the checked Convert; the LP64 backend maps integer
                    // address bits into its pointer representation. Do NOT
                    // weaken implicit pointer assignment or promise that an
                    // arbitrary integer is a valid dereferenceable address.
                    CType::Pointer(_) if value.ty.is_integer() => {},
                    CType::Pointer(_) => return Err(type_error(span,
                        "pointer cast requires an integer or pointer operand")),
                    CType::Integer { .. } => return Err(type_error(span,
                        "integer cast requires integer operand")),
                    _ => return Err(type_error(span, "unsupported cast type-name")),
                }
                // An explicit cast ends bit-field value-width promotion
                // provenance, even when the destination is the *same*
                // declared base type. The usual implicit convert() helper
                // can elide an identity conversion, which would wrongly
                // make -(unsigned long)small_unsigned_bitfield promote to int.
                if value.bit_field_width().is_some() && value.ty.same_type(&dest) {
                    Ok(CheckedExpr::value(dest,
                        CheckedExprKind::Convert(Box::new(value))))
                } else {
                    Ok(self.convert(value, &dest))
                }
            }
            Expr::Comma(lhs, rhs) => {
                // Both operands undergo their ordinary value conversions.
                // The comma operator sequences them and returns the rvalue
                // of the right expression, including void and pointer types.
                let left = self.check_expr(lhs, span)?.rvalue();
                let right = self.check_expr(rhs, span)?.rvalue();
                Ok(CheckedExpr::value(right.ty.clone(), CheckedExprKind::Comma(
                    Box::new(left), Box::new(right),
                )))
            }
            Expr::Assign(lhs, rhs) => {
                let lhs_span = lhs.location().unwrap_or(span);
                let rhs_span = rhs.location().unwrap_or(span);
                let direct_name = match lhs.without_location() {
                    Expr::Name(name) => Some(name.as_str()),
                    _ => None,
                };
                let lhs = self.check_expr(lhs, span)?;
                if lhs.category != Category::LValue || lhs.ty.is_const()
                    || lhs.ty.is_array() {
                    return Err(Diagnostic::coded(lhs_span, DiagnosticCode::SemanticInvalidAssignmentTarget, "left side of assignment must be a modifiable lvalue"));
                }
                let rhs_typed = self.check_expr(rhs, span)?;
                let rhs_typed = self.convert_for_assignment(rhs_typed, &lhs.ty, rhs, rhs_span)?;
                // Checking a direct name LHS visited it as a normal expression.
                // A plain assignment writes rather than reads that binding.
                if let Some(name) = direct_name {
                    self.write_warning_binding(name);
                }
                // Assignment yields an unqualified value; the target retains its storage qualifiers.
                let result_ty = lhs.ty.unqualified().clone();
                Ok(CheckedExpr::value(result_ty, CheckedExprKind::Assign(
                    Box::new(lhs),Box::new(rhs_typed))))
            }
            Expr::CompoundAssign(op, lhs, rhs) => {
                let lhs_span = lhs.location().unwrap_or(span);
                let rhs_span = rhs.location().unwrap_or(span);
                let lhs = self.check_expr(lhs, span)?;
                let arithmetic = matches!(op,
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod);
                let pointer_arithmetic = matches!(op, BinOp::Add | BinOp::Sub)
                    && matches!(lhs.ty.unqualified(), CType::Pointer(_));
                if lhs.category != Category::LValue || lhs.ty.is_const()
                    || !(lhs.ty.is_integer()
                        || matches!(lhs.ty.unqualified(), CType::Floating(_))
                        || pointer_arithmetic)
                {
                    return Err(Diagnostic::coded(lhs_span,
                        DiagnosticCode::SemanticInvalidAssignmentTarget,
                        "compound assignment requires a modifiable arithmetic lvalue or pointer +=/-="));
                }
                // Bitwise, shifts and remainder require integer operands on
                // *both* sides, even if the right side happens to be integer.
                let integer_only = matches!(op, BinOp::Mod | BinOp::BitAnd
                    | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr);
                if integer_only && !lhs.ty.is_integer() {
                    return Err(Diagnostic::coded(lhs_span,
                        DiagnosticCode::SemanticInvalidOperatorOperands,
                        "integer compound operator requires integer lvalue"));
                }
                let rhs_checked = self.check_expr(rhs, span)?.rvalue();
                let rhs_float = matches!(rhs_checked.ty.unqualified(), CType::Floating(_));
                let needs_integer = pointer_arithmetic || matches!(op,
                    BinOp::Mod | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr);
                if !(rhs_checked.ty.is_integer() || (rhs_float && !needs_integer)) {
                    return Err(Diagnostic::coded(rhs_span,
                        DiagnosticCode::SemanticInvalidOperatorOperands,
                        if needs_integer { "compound assignment requires integer operands" }
                        else { "compound assignment requires arithmetic operands" }));
                }
                let computation_ty = if pointer_arithmetic {
                    // C only permits +/- a scalar integer offset for pointers
                    // to complete object types, with element-sized scaling.
                    let CType::Pointer(element) = lhs.ty.unqualified() else { unreachable!() };
                    let complete = self.complete_tag_type(element.as_ref().clone(), lhs_span)?;
                    if complete.size_bytes(self.target).is_none() && !complete.is_variable_array() {
                        return Err(type_error(lhs_span,
                            "pointer arithmetic requires a complete object type"));
                    }
                    CType::Pointer(Box::new(complete))
                } else if arithmetic && !matches!(op, BinOp::Mod) {
                    self.target.common_arithmetic(
                        &lhs.integer_promotion_type(self.target),
                        &rhs_checked.integer_promotion_type(self.target))
                        .ok_or_else(|| type_error(span, "incompatible compound assignment operands"))?
                } else if matches!(op, BinOp::Mod | BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor) {
                    self.target.common_integer(
                        &lhs.integer_promotion_type(self.target),
                        &rhs_checked.integer_promotion_type(self.target))
                        .ok_or_else(|| type_error(span, "incompatible integer compound assignment operands"))?
                } else if matches!(op, BinOp::Shl | BinOp::Shr) {
                    lhs.integer_promotion_type(self.target)
                } else {
                    return Err(type_error(span, "unsupported compound assignment operator"));
                };
                // Shift and pointer offsets promote their right operand
                // independently; all other operations apply the usual
                // arithmetic conversions to both operands.
                let rhs_ty = if pointer_arithmetic ||
                    matches!(op, BinOp::Shl | BinOp::Shr)
                {
                    rhs_checked.integer_promotion_type(self.target)
                } else {
                    computation_ty.clone()
                };
                self.warn_constant_operator(*op, &computation_ty, &rhs_checked, rhs_span);
                // Compound assignment first converts the RHS for arithmetic,
                // then converts the computed value back to the LHS type.
                // Check both implicit conversions without counting the
                // compound LHS as an unrelated assignment initializer.
                if !pointer_arithmetic {
                    self.warn_implicit_sign_conversion(&lhs, &computation_ty, lhs_span);
                }
                self.warn_implicit_sign_conversion(&rhs_checked, &rhs_ty, rhs_span);
                if !pointer_arithmetic && arithmetic {
                    self.warn_implicit_float_conversion(&lhs, &computation_ty, lhs_span);
                    self.warn_implicit_float_conversion(&rhs_checked, &rhs_ty, rhs_span);
                }
                if !pointer_arithmetic {
                    // GCC classifies a narrowed compound store as
                    // -Wconversion, not -Wsign-conversion. At equal widths
                    // the signedness-changing store remains -Wsign-conversion.
                    match (computation_ty.unqualified(), lhs.ty.unqualified()) {
                        (CType::Integer { rank: source, .. },
                         CType::Integer { rank: dest, .. })
                            if self.target.bits(*dest) < self.target.bits(*source) =>
                        {
                            if self.warning_policy.enabled("conversion") {
                                self.conversion_warnings.borrow_mut().push(
                                    ReportedDiagnostic::warning(
                                        Diagnostic::semantic(lhs_span,
                                            "implicit compound assignment may change value"),
                                        "conversion",
                                    )
                                );
                            }
                        }
                        _ => self.warn_implicit_sign_conversion_type(
                            &computation_ty, &lhs.ty, None, lhs_span),
                    }
                }
                let rhs_checked = self.convert(rhs_checked, &rhs_ty);
                let result_ty = lhs.ty.unqualified().clone();
                Ok(CheckedExpr::value(result_ty, CheckedExprKind::CompoundAssign(
                    *op, Box::new(lhs), Box::new(rhs_checked), computation_ty)))
            }
            Expr::Update { target, increment, postfix } => {
                let target_span = target.location().unwrap_or(span);
                let checked = self.check_expr(target, target_span)?;
                if checked.category != Category::LValue || checked.ty.is_const()
                    || !(checked.ty.is_integer()
                        || matches!(checked.ty.unqualified(), CType::Floating(_) | CType::Pointer(_)))
                {
                    return Err(Diagnostic::coded(target_span,
                        DiagnosticCode::SemanticInvalidAssignmentTarget,
                        "increment/decrement requires a modifiable scalar lvalue"));
                }
                let computation_ty = if let CType::Pointer(pointee) = checked.ty.unqualified() {
                    let complete = self.complete_tag_type(pointee.as_ref().clone(), target_span)?;
                    if complete.size_bytes(self.target).is_none() && !complete.is_variable_array() {
                        return Err(type_error(target_span,
                            "increment/decrement requires pointer to complete object type"));
                    }
                    CType::Pointer(Box::new(complete))
                } else {
                    checked.integer_promotion_type(self.target)
                };
                // Prefix/postfix updates yield ordinary values; the target retains its qualifiers.
                let ty = checked.ty.unqualified().clone();
                Ok(CheckedExpr::value(ty, CheckedExprKind::Update {
                    target: Box::new(checked),
                    increment: *increment,
                    postfix: *postfix,
                    computation_ty,
                }))
            }
            Expr::Call(callee, args) => {
                // One typed builtin registry owns spelling, arity and target
                // lowering admission. Never turn an unimplemented GNU atomic
                // into a plain external call, regardless of a visible symbol.
                if let Expr::Name(name) = callee.without_location() {
                    // Ordinary user functions must not scan builtin registries.
                    if builtins::reserved_name(name) {
                        if let Some(checked) = self.check_reserved_builtin_call(name, args, span)? {
                            return Ok(checked);
                        }
                    }
                }
                let callee_span = callee.location().unwrap_or(span);
                let callee = self.check_expr(callee, span)?;
                // Keep direct named function calls in their existing IR form;
                // other function-value contexts use implicit pointer decay.
                let callee = if callee.category == Category::Function {
                    callee
                } else {
                    callee.rvalue()
                };
                let mut callee = callee;
                callee.ty = match callee.ty.clone() {
                    CType::Pointer(inner) => CType::Pointer(Box::new(self.try_complete_tag_type(*inner)?)),
                    other => self.try_complete_tag_type(other)?,
                };
                let signature = match &callee.ty {
                    CType::Function { result, params } => Some((result.as_ref(), params.as_slice(), false)),
                    CType::VariadicFunction { result, params } => Some((result.as_ref(), params.as_slice(), true)),
                    CType::UnprototypedFunction { result } => Some((result.as_ref(), &[][..], true)),
                    CType::Pointer(inner) => match inner.as_ref() {
                        CType::Function { result, params } => Some((result.as_ref(), params.as_slice(), false)),
                        CType::VariadicFunction { result, params } => Some((result.as_ref(), params.as_slice(), true)),
                    CType::UnprototypedFunction { result } => Some((result.as_ref(), &[][..], true)),
                        _ => None,
                    },
                    _ => None,
                };
                let Some((result, params, variadic)) = signature else {
                    return Err(Diagnostic::coded(callee_span, DiagnosticCode::SemanticNotCallable,
                        "called expression is not a function"));
                };
                if (variadic && args.len() < params.len()) || (!variadic && args.len() != params.len()) {
                    return Err(Diagnostic::coded(span, DiagnosticCode::SemanticWrongArgumentCount,
                        if variadic {
                            format!("variadic function requires at least {} arguments, got {}", params.len(), args.len())
                        } else {
                            format!("function expects {} arguments, got {}", params.len(), args.len())
                        }));
                }
                let mut checked_args = Vec::with_capacity(args.len());
                for (arg, ty) in args.iter().zip(params) {
                    let typed = self.check_expr(arg, span)?;
                    checked_args.push(self.convert_for_assignment(typed, ty, arg,
                        arg.location().unwrap_or(span))?);
                }
                // C default argument promotions apply to ellipsis and non-prototype arguments.
                for arg in args.iter().skip(params.len()) {
                    let typed = self.check_expr(arg, span)?.rvalue();
                    if matches!(typed.ty.unqualified(), CType::Struct { .. } | CType::Union { .. }) {
                        checked_args.push(typed);
                        continue;
                    }
                    if !typed.ty.is_scalar() {
                        return Err(type_error(arg.location().unwrap_or(span),
                            "variadic argument requires a scalar or complete aggregate type"));
                    }
                    let promoted = if matches!(typed.ty, CType::Floating(mini_c_syntax::ast::FloatRank::Float)) {
                        CType::Floating(mini_c_syntax::ast::FloatRank::Double)
                    } else {
                        typed.integer_promotion_type(self.target)
                    };
                    checked_args.push(if promoted == typed.ty {
                        typed
                    } else {
                        CheckedExpr::value(promoted, CheckedExprKind::Convert(Box::new(typed)))
                    });
                }
                let ty = result.clone();
                Ok(CheckedExpr::value(ty, CheckedExprKind::Call(Box::new(callee), checked_args)))
            }
        }
    }
}

/// Opt-in bounded syntax + semantic error collection. Each completed function
/// is released immediately; a failed semantic item does not poison later items.
/// The checker retains only committed file-scope declarations.
pub fn diagnose_stream_recovering(
    parser: &mut mini_c_syntax::parser::Parser<'_>,
    checker: &mut Checker,
    max_errors: usize,
) -> Vec<Diagnostic> {
    let mut errors = parser.for_each_item_diagnosing(max_errors, |item, remaining, damaged| {
        checker.check_item_diagnostics_impl(item, remaining, damaged)
    });
    if errors.is_empty() && max_errors > 0 {
        if let Err(error) = checker.finish_translation_unit() { errors.push(error); }
    }
    errors
}

/// Consume one translation unit without collecting its function ASTs.
/// The caller can consume/drop each checked function immediately.
pub fn check_stream<S, F>(parser: &mut S, checker: &mut Checker, mut receive: F) -> Result<(), Diagnostic>
where
    S: ItemSource<Error = Diagnostic>,
    F: FnMut(CheckedItem) -> Result<(), Diagnostic>,
{
    while let Some(item) = parser.next_item()? {
        receive(checker.check_item(item)?)?;
    }
    checker.finish_translation_unit()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod warning_tests;
