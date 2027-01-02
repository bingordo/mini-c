//! Optional, backend-only Cranelift object emitter for typed Mini-C functions.
//! No dependency from syntax or sema to Cranelift, and no TU-sized AST.
//!
//! Supports native x86-64 ELF functions, stack objects, and integer-initialized
//! or zero-initialized global objects. Unsupported features fail explicitly.
use cranelift_codegen::ir::{self, condcodes::{FloatCC, IntCC}, types, AbiParam, InstBuilder, Value};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{default_libcall_names, DataId, FuncId, Linkage as ClLinkage, Module};
use cranelift_module::DataDescription;
use cranelift_object::{ObjectBuilder, ObjectModule};
use object::{RelocationEncoding, RelocationFlags, RelocationKind, SymbolScope};
use object::write::{Relocation, StandardSection};
use mini_c_sema::builtins::BitManipKind;
use mini_c_sema::{
    implicit_function_name_symbol, Category, CType, CheckedDecl, CheckedExpr,
    CheckedExprKind, CheckedFunction, CheckedItem, CheckedStmt, Checker,
    IntRank, Linkage, Target,
};
use mini_c_syntax::{ast::{BinOp, FloatRank, UnOp, StorageClass}, parser::Parser, stream::ItemSource};
use std::collections::{BTreeMap, HashMap, HashSet};

mod sysv_aggregate;

type Result<T> = std::result::Result<T, String>;

fn bitmanip_width_mask(bits:u8)->u64 {
    if bits==64 {u64::MAX} else {(1u64<<bits)-1}
}

/// Reference scalar PEXT/PDEP semantics shared with constant folding.
fn pext_scalar(bits:u8, source:u64, control:u64)->u64 {
    let limit=bitmanip_width_mask(bits);
    let source=source&limit;
    let mut control=control&limit;
    let mut out=0u64;
    let mut out_bit=1u64;
    while control!=0 {
        let lowest=control.isolate_lowest_one();
        if source & lowest != 0 { out |= out_bit; }
        out_bit <<= 1;
        control &= control - 1;
    }
    out & limit
}

fn pdep_scalar(bits:u8, source:u64, control:u64)->u64 {
    let limit=bitmanip_width_mask(bits);
    let source=source&limit;
    let mut control=control&limit;
    let mut out=0u64;
    let mut source_bit=1u64;
    while control!=0 {
        let lowest=control.isolate_lowest_one();
        if source & source_bit != 0 { out |= lowest; }
        source_bit <<= 1;
        control &= control - 1;
    }
    out & limit
}

fn scalar_type(ty: &CType) -> Result<ir::Type> {
    // Object qualifiers affect modifiability, not physical ABI storage.
    match ty.unqualified() {
        CType::Integer { rank: IntRank::Bool | IntRank::Char, .. } => Ok(types::I8),
        CType::Integer { rank: IntRank::Short, .. } => Ok(types::I16),
        CType::Integer { rank: IntRank::Int, .. } => Ok(types::I32),
        CType::Integer { rank: IntRank::Long | IntRank::LongLong, .. } | CType::Pointer(_) => Ok(types::I64),
        CType::Floating(FloatRank::Float) => Ok(types::F32),
        CType::Floating(FloatRank::Double) => Ok(types::F64),
        CType::Struct { .. } | CType::Union { .. } | CType::TagRef { .. } |
        CType::Array(..) | CType::VariableArray(..) => Err(format!(
            "unsupported SysV aggregate-by-value ABI for {ty:?}; use pointer parameters/returns"
        )),
        _ => Err(format!("unsupported scalar type {ty:?}")),
    }
}

/// Select memory semantics from the accessed object, not its rvalue or pointee.
fn memory_flags(ty: &CType) -> ir::MemFlagsData {
    ir::MemFlagsData::new().with_volatile(ty.is_volatile())
}

/// Detect volatile storage within an object, not within pointer pointees.
fn has_volatile_storage(ty: &CType) -> bool {
    ty.is_volatile() || match ty.unqualified() {
        CType::Array(element, _) | CType::VariableArray(element, _) =>
            has_volatile_storage(element),
        CType::Struct { members, .. } | CType::Union { members, .. } =>
            members.iter().any(|field| has_volatile_storage(&field.ty)),
        _ => false,
    }
}

/// Reject whole-object accesses until aggregate copy lowering preserves
/// volatile member access widths and counts.
fn check_aggregate_access(ty: &CType) -> Result<()> {
    if is_aggregate(ty) && has_volatile_storage(ty) {
        return Err("volatile aggregate memory accesses are unsupported".into());
    }
    Ok(())
}

fn unsupported_volatile_type(ty: &CType) -> bool {
    match ty.unqualified() {
        CType::Struct { members, .. } | CType::Union { members, .. } =>
            members.iter().any(|field| unsupported_volatile_type(&field.ty)),
        // Element accesses use ordinary checked scalar lvalues. Retain the
        // guard for top-level qualified array typedefs until decay preserves
        // their qualification, and for arrays of unsupported aggregates.
        CType::Array(element, _) | CType::VariableArray(element, _) =>
            ty.is_volatile() || unsupported_volatile_type(element),
        CType::Pointer(inner) => unsupported_volatile_type(inner),
        CType::Function { result, params } | CType::VariadicFunction { result, params } =>
            unsupported_volatile_type(result) || params.iter().any(unsupported_volatile_type),
        CType::UnprototypedFunction { result } => unsupported_volatile_type(result),
        _ => false,
    }
}

/// Volatile storage in an array, excluding qualifiers on pointer pointees.
fn volatile_array_element(ty: &CType) -> bool {
    match ty.unqualified() {
        CType::Array(element, _) | CType::VariableArray(element, _) =>
            volatile_array_element(element),
        _ => ty.is_volatile(),
    }
}

enum ArrayInitValue<'a> {
    Expr(&'a CheckedExpr),
    Byte(u8),
}

/// Normalize checked dense, sparse and deep array initializers into scalar
/// stores. A later designator may replace a byte of an earlier string.
/// Visit explicit checked initializer entries without duplicating the
/// dense, sparse and deep designator representation handling.
fn visit_initializer_entries<'a>(
    init: &'a CheckedExpr,
    mut visit: impl FnMut(&[usize], &'a CheckedExpr) -> Result<()>,
) -> Result<bool> {
    match &init.kind {
        CheckedExprKind::Initializer(values) => {
            for (index, value) in values.iter().enumerate() { visit(&[index], value)?; }
        }
        CheckedExprKind::SparseInitializer(values) => {
            for (index, value) in values { visit(&[*index], value)?; }
        }
        CheckedExprKind::DeepInitializer(values) => {
            for (path, value) in values { visit(path, value)?; }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn collect_array_init<'a>(
    ty: &CType, init: &'a CheckedExpr, offset: u64,
    entries: &mut std::collections::BTreeMap<u64, ArrayInitValue<'a>>,
) -> Result<()> {
    if let Some((prefix, _)) = char_array_initializer_prefix(ty, init)? {
        for (i, &byte) in prefix.iter().enumerate() {
            let at = offset.checked_add(i as u64).ok_or("array initializer offset overflow")?;
            entries.insert(at, ArrayInitValue::Byte(byte));
        }
        return Ok(());
    }
    let mut child = |path: &[usize], value: &'a CheckedExpr| -> Result<()> {
        let (element, delta, bits) = initializer_subobject(ty, path)?;
        if bits.is_some() { return Err("volatile array bit-field initializer unsupported".into()); }
        collect_array_init(&element, value,
            offset.checked_add(delta).ok_or("array initializer offset overflow")?, entries)
    };
    if !visit_initializer_entries(init, &mut child)? {
        scalar_type(ty)?;
        entries.insert(offset, ArrayInitValue::Expr(init));
    }
    Ok(())
}

fn is_aggregate(ty: &CType) -> bool {
    matches!(ty.unqualified(), CType::Struct { .. } | CType::Union { .. })
}

/// An aggregate's ABI class, independent of whether it is returned or passed.
/// Large objects and unaligned fields must use the MEMORY class; alignment is
/// enforced only when a real stack-argument transport is selected.
fn aggregate_class(ty: &CType) -> Result<sysv_aggregate::AggregateAbi> {
    check_aggregate_access(ty)?;
    sysv_aggregate::classify_aggregate(ty)
}

/// The Cranelift x64 backend expects the stack argument size rounded to an
/// eightbyte. Bound object size to avoid quadratic/huge inline copy emission
/// until the memcpy builtin infrastructure is available.
fn stack_aggregate_size(ty: &CType) -> Result<u32> {
    let size = ty.size_bytes(Target::default())
        .ok_or("incomplete stack-passed aggregate")?;
    if size == 0 {
        return Err("unsupported SysV aggregate-by-value ABI: zero-sized stack object".into());
    }
    let aligned = size.checked_add(7).ok_or("stack aggregate size overflow")? / 8 * 8;
    u32::try_from(aligned).map_err(|_| "stack aggregate size exceeds u32".into())
}

/// StructArgument records a byte count, not an explicit stack alignment.
/// Reject real stack-passed arguments whose alignment exceeds the normal
/// eightbyte stack slot instead of emitting an under-aligned ABI slot.
fn stack_argument_param(ty: &CType) -> Result<AbiParam> {
    if ty.align_bytes(Target::default()).is_some_and(|align| align > 8) {
        return Err("unsupported SysV aggregate-by-value ABI: over-aligned stack transport".into());
    }
    Ok(AbiParam::special(types::I64,
        ir::ArgumentPurpose::StructArgument(stack_aggregate_size(ty)?)))
}

fn returns_in_memory(result: &CType) -> Result<bool> {
    Ok(is_aggregate(result) &&
        aggregate_class(result)? == sysv_aggregate::AggregateAbi::Memory)
}

/// Flatten x86-64 SysV aggregate eightbytes into occupied ABI register chunks,
/// preserving each chunk's original byte offset. NO_CLASS pure-padding
/// eightbytes produce no register value.
///
/// SSE chunks containing two floats are transported as raw F64 bits; no FP
/// arithmetic is performed on their packed representation. A final four-byte
/// SSE chunk uses F32 to avoid reading past the end of the C object.
fn aggregate_register_chunks(ty: &CType) -> Result<Vec<(u64, ir::Type)>> {
    use sysv_aggregate::{AggregateAbi, EightbyteClass};
    match aggregate_class(ty)? {
        AggregateAbi::Memory => Err(format!(
            "unsupported SysV aggregate-by-value ABI: MEMORY class for {ty:?}"
        )),
        AggregateAbi::Registers(classes) => {
            let size = ty.size_bytes(Target::default())
                .ok_or("incomplete SysV aggregate")?;
            Ok(classes.into_iter().enumerate().filter_map(|(index, class)| {
                let start = index as u64 * 8;
                let ty = match class {
                    EightbyteClass::NoClass => return None,
                    EightbyteClass::Integer => types::I64,
                    EightbyteClass::Sse if size.saturating_sub(start) <= 4 => types::F32,
                    EightbyteClass::Sse => types::F64,
                };
                Some((start, ty))
            }).collect())
        }
    }
}

/// Flatten occupied ABI register types for a signature or parameter count.
fn aggregate_abi_types(ty: &CType) -> Result<Vec<ir::Type>> {
    Ok(aggregate_register_chunks(ty)?.into_iter()
        .map(|(_, ty)| ty).collect())
}

fn signature(module: &ObjectModule, ty: &CType) -> Result<ir::Signature> {
    match ty {
        CType::Function { params, result } => signature_for_params(module, params, result),
        CType::VariadicFunction { params, result } => variadic_signature(module, params, result),
        CType::UnprototypedFunction { result } => signature_for_params(module, &[], result),
        _ => Err("function declaration requires a function type".into()),
    }
}

/// Count occupied SysV GP and SSE argument registers from a fixed-parameter
/// signature. StructArgument entries live entirely on the stack.
fn abi_register_usage(params: &[AbiParam]) -> (usize, usize) {
    let mut gp = 0usize;
    let mut sse = 0usize;
    for param in params {
        if matches!(param.purpose, ir::ArgumentPurpose::StructArgument(_)) {
            continue;
        }
        if matches!(param.value_type, types::F32 | types::F64) {
            sse += 1;
        } else {
            gp += 1;
        }
    }
    (gp.min(6), sse.min(8))
}

/// SysV variadic definitions need all incoming GP/SSE register slots (including
/// unused ones) plus a pointer to the first stack argument. Append capture-only
/// parameters after the fixed signature: remaining GP value regs, remaining SSE
/// regs, and a StructArgument(8) pointer to the incoming overflow area.
fn variadic_signature(module: &ObjectModule, params: &[CType], result: &CType)
    -> Result<ir::Signature>
{
    let mut sig = signature_for_params(module, params, result)?;
    let (gp_used, sse_used) = abi_register_usage(&sig.params);
    for _ in gp_used..6 {
        sig.params.push(AbiParam::new(types::I64));
    }
    for _ in sse_used..8 {
        sig.params.push(AbiParam::new(types::F64));
    }
    sig.params.push(AbiParam::special(
        types::I64, ir::ArgumentPurpose::StructArgument(8),
    ));
    Ok(sig)
}

fn signature_for_params(module: &ObjectModule, params: &[CType], result: &CType) -> Result<ir::Signature> {
    let mut sig = module.make_signature();
    // MEMORY-class results are returned into a caller-provided object. The
    // hidden pointer consumes RDI and the callee returns it in RAX.
    let has_sret = returns_in_memory(result)?;
    if has_sret {
        // Bound the generated inline object copy on all call/return paths.
        stack_aggregate_size(result)?;
        sig.params.push(AbiParam::special(
            types::I64, ir::ArgumentPurpose::StructReturn,
        ));
    }
    // SysV allocates independent GP (6) and SSE (8) argument registers.
    // If either class is exhausted, the *entire* aggregate goes to memory.
    let mut gp_used = usize::from(has_sret);
    let mut sse_used = 0usize;
    for param in params {
        if is_aggregate(param) {
            match aggregate_class(param)? {
                sysv_aggregate::AggregateAbi::Memory => {
                    sig.params.push(stack_argument_param(param)?);
                }
                sysv_aggregate::AggregateAbi::Registers(_) => {
                    let registers = aggregate_abi_types(param)?;
                    let gp_count = registers.iter().filter(|&&ty| ty == types::I64).count();
                    let sse_count = registers.len() - gp_count;
                    if gp_count > 6usize.saturating_sub(gp_used)
                        || sse_count > 8usize.saturating_sub(sse_used)
                    {
                        // No partial register assignment: the complete
                        // object is passed on the outgoing argument stack.
                        sig.params.push(stack_argument_param(param)?);
                    } else {
                        gp_used += gp_count;
                        sse_used += sse_count;
                        sig.params.extend(registers.into_iter().map(AbiParam::new));
                    }
                }
            }
        } else {
            let scalar = scalar_type(param)?;
            if scalar == types::F32 || scalar == types::F64 {
                sse_used = (sse_used + 1).min(8);
            } else {
                gp_used = (gp_used + 1).min(6);
            }
            sig.params.push(AbiParam::new(scalar));
        }
    }
    if result.unqualified() != &CType::Void {
        if has_sret {
            // Cranelift's SysV ABI implementation handles the hidden sret
            // pointer and its machine-level result convention; IR returns
            // must be empty when the StructReturn parameter is present.
        } else if is_aggregate(result) {
            sig.returns.extend(aggregate_abi_types(result)?.into_iter().map(AbiParam::new));
        } else {
            sig.returns.push(AbiParam::new(scalar_type(result)?));
        }
    }
    Ok(sig)
}

#[derive(Clone)]
struct KnownFunction {
    id: FuncId,
    ty: CType,
    /// Linker-facing symbol; lookup in this map still uses the C identifier.
    link_name: String,
    defined: bool,
}

/// Interned SysV variadic tail thunk. Cranelift puts all fixed CLIF arguments
/// in their ordinary GP/XMM registers and stack slots, but has no special AL
/// register-value operand on a variadic call. The wrapper sets AL to the number
/// of vector argument registers used, then tail-jumps.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SysvThunkTarget {
    Direct(FuncId),
    /// The extra pointer follows all real arguments in the fixed signature.
    IndirectRegister(u8),
    IndirectStack(i32),
}

/// One wrapper is valid for all callsites with the same complete lowered call
/// signature and jump setup. The signature carries parameter classes, stack
/// layouts, returns and sret rules; the target distinguishes a direct symbol
/// from each indirect register/stack target location.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SysvVarargThunkKey {
    signature: ir::Signature,
    target: SysvThunkTarget,
    sse_count: u8,
}

struct SysvVarargThunk {
    wrapper: FuncId,
    target: SysvThunkTarget,
    sse_count: u8,
}

#[derive(Default)]
struct SysvVarargThunks {
    entries: Vec<SysvVarargThunk>,
    by_key: HashMap<SysvVarargThunkKey, FuncId>,
}

/// Fully checked external function prototype waiting for its first
/// code-generation boundary. This permits later GNU asm declarations to
/// finalize the actual ELF symbol name before registration with Cranelift.
struct PendingFunction {
    ty: CType,
    link_name: String,
    linkage: Linkage,
}

#[derive(Clone)]
enum RelocationSource {
    Object(String, i64),
    Literal(Vec<u8>, i64),
}

#[derive(Clone)]
enum RelocationTarget {
    Object(String, i64),
    Literal(DataId, i64),
}

struct KnownData {
    id: DataId,
    ty: CType,
    linkage: Linkage,
    writable: bool,
    thread_local: bool,
    /// Boxed so finalization can move the payload into DataDescription without
    /// copying it while relocation metadata stays in the data map.
    initialized: Option<Box<[u8]>>,
    address_of: Option<(String, i64)>,
    string_address: Option<(DataId, i64)>,
    /// Multiple pointer fields can carry independent ELF data relocations.
    aggregate_relocations: Vec<(u32, RelocationTarget)>,
    tentative: bool,
}

/// Materialize C99's private `__func__` array only on an actual address or
/// static-relocation use. The checker-visible identifier and its type already
/// exist; unreferenced functions emit no backing data at all.
fn materialize_function_name_data(
    module: &mut ObjectModule,
    data: &mut BTreeMap<String, KnownData>,
    function_name: &str,
) -> Result<()> {
    let name = implicit_function_name_symbol(function_name);
    if data.contains_key(&name) { return Ok(()); }
    let mut bytes = function_name.as_bytes().to_vec();
    bytes.push(0);
    let bound = u64::try_from(bytes.len())
        .map_err(|_| "C99 __func__ string is too large")?;
    let ty = CType::Array(Box::new(
        CType::Integer { rank: IntRank::Char,
            unsigned: !Target::default().char_is_signed }.with_const()),
        Some(bound));
    let id = module.declare_data(&name, ClLinkage::Local, false, false)
        .map_err(|e| format!("declaring global '{name}': {e}"))?;
    data.insert(name, KnownData {
        id, ty, linkage: Linkage::Internal, writable: false, thread_local: false,
        initialized: Some(bytes.into_boxed_slice()), address_of: None,
        string_address: None, aggregate_relocations: Vec::new(), tentative: false,
    });
    Ok(())
}

/// Validate a narrow string initializer for a character array and return the
/// literal prefix to copy along with the declared array size. The checked IR
/// keeps narrow strings as byte arrays rather than decaying them to pointers.
/// C permits omitting the final NUL only when the declared array bound exactly
/// fits the nonterminating characters.
fn char_array_initializer_prefix<'a>(
    ty: &CType, initializer: &'a CheckedExpr,
) -> Result<Option<(&'a [u8], u64)>> {
    let (CType::Array(element, Some(bound)), CheckedExprKind::StringLiteral(source)) =
        (ty, &initializer.kind)
    else { return Ok(None); };
    if !matches!(element.unqualified(), CType::Integer { rank: IntRank::Char, .. }) {
        return Err("string initializer requires an array of character type".into());
    }
    let count = usize::try_from(*bound).map_err(|_| "character array exceeds host size")?;
    if count < source.len().saturating_sub(1) {
        return Err("string initializer exceeds character array bound".into());
    }
    Ok(Some((&source[..count.min(source.len())], *bound)))
}

/// Padded bytes for static data emission, where the ELF payload needs the
/// complete object representation. Local automatic arrays use the prefix
/// helper and a separate bounded zero fill instead.
fn char_array_initializer_bytes(
    ty: &CType, initializer: &CheckedExpr,
) -> Result<Option<Vec<u8>>> {
    let Some((prefix, total)) = char_array_initializer_prefix(ty, initializer)? else {
        return Ok(None);
    };
    let total = usize::try_from(total).map_err(|_| "character array exceeds host size")?;
    let mut bytes = vec![0u8; total];
    bytes[..prefix.len()].copy_from_slice(prefix);
    Ok(Some(bytes))
}

/// Resolve a fully checked initializer path to the target aggregate
/// subobject and its byte displacement. Both global packing and stack
/// initialization use this to keep mixed struct/array designators identical.
fn initializer_subobject(
    ty: &CType, path: &[usize],
) -> Result<(CType, u64, Option<mini_c_sema::types::BitField>)> {
    let mut current = ty;
    let mut offset = 0u64;
    let mut bits = None;
    for &index in path {
        let (next, delta, field_bits) = match current.unqualified() {
            CType::Struct { members, .. } | CType::Union { members, .. } => {
                let field = members.get(index).ok_or("invalid checked initializer field")?;
                (&field.ty, field.offset, field.bit_field)
            }
            CType::Array(element, Some(bound)) => {
                if u64::try_from(index).map_or(true, |i| i >= *bound) {
                    return Err("invalid checked initializer array index".into());
                }
                let stride = element.size_bytes(Target::default())
                    .ok_or("incomplete nested initializer element")?;
                (element.as_ref(), u64::try_from(index)
                    .map_err(|_| "nested initializer array index too large")?
                    .checked_mul(stride)
                    .ok_or("nested initializer array offset overflow")?, None)
            }
            _ => return Err("nested initializer path enters a nonaggregate".into()),
        };
        offset = offset.checked_add(delta)
            .ok_or("nested initializer byte offset overflow")?;
        current = next;
        bits = field_bits;
    }
    Ok((current.clone(), offset, bits))
}

/// Convert the shared checked address decomposition into a relocation source.
fn static_relocation_source(expr: &CheckedExpr) -> Option<RelocationSource> {
    let (root, addend) = mini_c_sema::const_eval::static_address(expr, Target::default())?;
    match &root.kind {
        CheckedExprKind::Name(name) => Some(RelocationSource::Object(name.clone(), addend)),
        CheckedExprKind::StaticCompoundLiteral { symbol, .. } =>
            Some(RelocationSource::Object(symbol.clone(), addend)),
        CheckedExprKind::StringLiteral(bytes) =>
            Some(RelocationSource::Literal(bytes.clone(), addend)),
        _ => None,
    }
}

/// Flatten a checked aggregate constant initializer into ELF bytes.
/// Dynamic nonconstant expressions and objects exceeding the codegen guard
/// are rejected explicitly. Relocations remain separate from raw bytes.
type StaticAggregate = (Vec<u8>, Vec<(u32, RelocationSource)>);

fn static_integer_initializer_value(init: &CheckedExpr) -> Result<i128> {
    match mini_c_sema::const_eval::evaluate_arithmetic(init, Target::default()) {
        Ok(mini_c_sema::const_eval::ScalarConstant::Integer(value)) => Ok(value),
        Ok(mini_c_sema::const_eval::ScalarConstant::Float(_)) =>
            Err("expected an integer initializer value".into()),
        Err(why) => Err(why.to_string()),
    }
}

fn static_fp_initializer_bytes(ty: &CType, init: &CheckedExpr) -> Result<Option<Vec<u8>>> {
    let CType::Floating(rank) = ty.unqualified() else { return Ok(None); };
    let value = match mini_c_sema::const_eval::evaluate_arithmetic(init, Target::default())? {
        mini_c_sema::const_eval::ScalarConstant::Float(value) => value,
        mini_c_sema::const_eval::ScalarConstant::Integer(value) => match rank {
            FloatRank::Float => f64::from(value as f32),
            FloatRank::Double => value as f64,
            _ => return Err("unsupported static floating initializer".into()),
        },
    };
    match rank {
        FloatRank::Float => Ok(Some((value as f32).to_le_bytes().to_vec())),
        FloatRank::Double => Ok(Some(value.to_le_bytes().to_vec())),
        _ => Err("unsupported static floating initializer".into()),
    }
}

fn static_initializer_bytes(
    ty: &CType, init: &CheckedExpr,
) -> Result<Option<StaticAggregate>> {
    if !matches!(&init.kind,
        CheckedExprKind::Initializer(_) | CheckedExprKind::SparseInitializer(_)
        | CheckedExprKind::DeepInitializer(_))
    { return Ok(None); }
    let size = ty.size_bytes(Target::default()).ok_or("incomplete aggregate initializer")?;
    let size = usize::try_from(size).map_err(|_| "oversized aggregate initializer")?;
    let mut bytes = vec![0u8; size];
    let mut relocations = Vec::new();

    /// Pack one checked C bit-field into its declared storage unit. Use
    /// the same type-sized 8/16/32/64-bit units as runtime read-modify-write,
    /// preserving every neighboring field and any initialized ordinary bytes.
    fn fill_bits(
        out: &mut [u8], at: usize, info: mini_c_sema::types::BitField,
        ty: &CType, init: &CheckedExpr,
    ) -> Result<()> {
        let unit_bytes = usize::try_from(ty.size_bytes(Target::default())
            .ok_or("incomplete bit-field base type")?)
            .map_err(|_| "bit-field base type too wide")?;
        if !matches!(unit_bytes, 1 | 2 | 4 | 8) {
            return Err("unsupported bit-field allocation unit".into());
        }
        let end = at.checked_add(unit_bytes).ok_or("bit-field offset overflow")?;
        let bytes = out.get_mut(at..end)
            .ok_or("bit-field storage extends beyond aggregate")?;
        let value = static_integer_initializer_value(init)
            .map_err(|why| format!("nonconstant bit-field initializer: {why}"))?;
        let mask = if info.width == 64 {
            u64::MAX
        } else {
            (1u64 << info.width) - 1
        };
        let field_mask = mask << info.shift;
        let mut previous = [0u8; 8];
        previous[..unit_bytes].copy_from_slice(bytes);
        let old = u64::from_le_bytes(previous);
        let packed = (old & !field_mask)
            | (((value as u64) & mask) << info.shift);
        bytes.copy_from_slice(&packed.to_le_bytes()[..unit_bytes]);
        Ok(())
    }

    fn fill(
        out: &mut [u8], relocations: &mut Vec<(u32, RelocationSource)>,
        ty: &CType, init: &CheckedExpr, offset: usize,
    ) -> Result<()> {
        let size = usize::try_from(ty.size_bytes(Target::default())
            .ok_or("incomplete initialized object")?)
            .map_err(|_| "oversized initialized object")?;
        let end = offset.checked_add(size).ok_or("initializer byte offset overflow")?;
        if end > out.len() { return Err("initializer extends beyond object bounds".into()); }
        match (&init.kind, ty.unqualified()) {
            (CheckedExprKind::Initializer(values), CType::Struct { members, .. }) |
            (CheckedExprKind::Initializer(values), CType::Union { members, .. }) => {
                for (value, member) in values.iter().zip(members.iter()) {
                    let displacement = usize::try_from(member.offset)
                        .map_err(|_| "oversized struct member offset")?;
                    let at = offset.checked_add(displacement)
                        .ok_or("struct member offset overflow")?;
                    if let Some(info) = member.bit_field {
                        fill_bits(out, at, info, &member.ty, value)?;
                    } else {
                        fill(out, relocations, &member.ty, value, at)?;
                    }
                }
            }
            (CheckedExprKind::Initializer(values), CType::Array(element, Some(_))) => {
                let stride = usize::try_from(element.size_bytes(Target::default())
                    .ok_or("incomplete array element")?).map_err(|_| "oversized array element")?;
                for (index, value) in values.iter().enumerate() {
                    let displacement = index.checked_mul(stride).ok_or("array offset overflow")?;
                    fill(out, relocations, element, value,
                        offset.checked_add(displacement).ok_or("array offset overflow")?)?;
                }
            }
            (CheckedExprKind::SparseInitializer(entries),
             CType::Struct { members, .. } | CType::Union { members, .. }) => {
                for (index, value) in entries {
                    let member = members.get(*index)
                        .ok_or("invalid checked initializer member index")?;
                    let displacement = usize::try_from(member.offset)
                        .map_err(|_| "oversized aggregate member offset")?;
                    let at = offset.checked_add(displacement)
                        .ok_or("aggregate member offset overflow")?;
                    if let Some(info) = member.bit_field {
                        fill_bits(out, at, info, &member.ty, value)?;
                    } else {
                        fill(out, relocations, &member.ty, value, at)?;
                    }
                }
            }
            (CheckedExprKind::SparseInitializer(entries),
             CType::Array(element, Some(_))) => {
                let stride = usize::try_from(element.size_bytes(Target::default())
                    .ok_or("incomplete array element")?).map_err(|_| "oversized array element")?;
                for (index, value) in entries {
                    let displacement = index.checked_mul(stride).ok_or("array offset overflow")?;
                    fill(out, relocations, element, value,
                        offset.checked_add(displacement).ok_or("array offset overflow")?)?;
                }
            }
            (CheckedExprKind::DeepInitializer(entries), _) => {
                for (path, value) in entries {
                    let (element, displacement, bits) = initializer_subobject(ty, path)?;
                    let displacement = usize::try_from(displacement)
                        .map_err(|_| "oversized nested initializer byte offset")?;
                    let at = offset.checked_add(displacement)
                        .ok_or("nested initializer byte offset overflow")?;
                    if let Some(info) = bits {
                        fill_bits(out, at, info, &element, value)?;
                    } else {
                        fill(out, relocations, &element, value, at)?;
                    }
                }
            }
            _ => {
                if let Some(string) = char_array_initializer_bytes(ty, init)? {
                    out[offset..end].copy_from_slice(&string);
                } else if let Some(bytes) = static_fp_initializer_bytes(ty, init)? {
                    out[offset..end].copy_from_slice(&bytes);
                } else if ty.is_integer() {
                    let value = static_integer_initializer_value(init)
                        .map_err(|e| format!("nonconstant aggregate initializer: {e}"))?;
                    out[offset..end].copy_from_slice(&value.to_le_bytes()[..size]);
                } else if matches!(ty.unqualified(), CType::Pointer(_)) {
                    let mut source = init;
                    while let CheckedExprKind::Convert(inner) = &source.kind { source = inner; }
                    if mini_c_sema::const_eval::evaluate(source, Target::default()) == Ok(0) {
                        out[offset..end].fill(0);
                    } else {
                        let target = static_relocation_source(init)
                            .ok_or("aggregate pointer initializer requires constant object address")?;
                        let offset = u32::try_from(offset)
                            .map_err(|_| "aggregate relocation offset overflow")?;
                        relocations.push((offset, target));
                    }
                } else {
                    return Err("unsupported aggregate constant initializer".into());
                }
            }
        }
        Ok(())
    }
    fill(&mut bytes, &mut relocations, ty, init, 0)?;
    Ok(Some((bytes, relocations)))
}

fn intern_string(
    module: &mut ObjectModule,
    strings: &mut HashMap<Vec<u8>, DataId>,
    bytes: &[u8],
) -> Result<DataId> {
    if let Some(&id) = strings.get(bytes) {
        return Ok(id);
    }
    let name = format!(".Lmini_c_string_{}", strings.len());
    let id = module.declare_data(&name, ClLinkage::Local, false, false)
        .map_err(|e| format!("declaring string literal: {e}"))?;
    let mut desc = DataDescription::new();
    desc.define(bytes.to_vec().into_boxed_slice());
    desc.set_align(1);
    module.define_data(id, &desc)
        .map_err(|e| format!("defining string literal: {e}"))?;
    strings.insert(bytes.to_vec(), id);
    Ok(id)
}

/// One object module is built incrementally. Completed checked functions are
/// compiled and discarded immediately; only named signatures/FuncIds survive.
pub struct Compiler {
    module: ObjectModule,
    functions: HashMap<String, KnownFunction>,
    pending_functions: HashMap<String, PendingFunction>,
    external_defining_declarations: std::collections::HashSet<String>,
    inline_candidates: Vec<CheckedFunction>,
    vararg_thunks: SysvVarargThunks,
    /// Ordered by source symbol name so final ELF data layout is reproducible.
    data: BTreeMap<String, KnownData>,
    strings: HashMap<Vec<u8>, DataId>,
    memcpy: Option<FuncId>,
    memset: Option<FuncId>,
}

#[cfg(test)]
thread_local! {
    static CFG_REBUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENTRY_FACT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Compiler {
    pub fn new() -> Result<Self> {
        if !cfg!(all(target_arch = "x86_64", target_os = "linux")) {
            return Err("M2.5 currently supports native x86-64 Linux ELF only".into());
        }
        let mut flags = settings::builder();
        flags.set("is_pic", "true").map_err(|e| e.to_string())?;
        flags.set("tls_model", "elf_gd").map_err(|e| e.to_string())?;
        let isa = cranelift_native::builder()
            .map_err(|e| format!("native Cranelift target: {e}"))?
            .finish(settings::Flags::new(flags))
            .map_err(|e| e.to_string())?;
        let object = ObjectBuilder::new(isa, "mini-c", default_libcall_names())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            module: ObjectModule::new(object),
            functions: HashMap::new(), pending_functions: HashMap::new(),
            external_defining_declarations: std::collections::HashSet::new(),
            inline_candidates: Vec::new(),
            vararg_thunks: SysvVarargThunks::default(),
            data: BTreeMap::new(), strings: HashMap::new(),
            memcpy: None, memset: None,
        })
    }

    fn declare(&mut self, name: &str, ty: &CType, linkage: Linkage, definition: bool,
        asm_label: Option<&str>) -> Result<FuncId> {
        // glibc can first declare an ordinary function and later attach a
        // GNU assembler linkage label to a compatible redeclaration. Before
        // any function bodies have been emitted, the old imported symbol has
        // no code references, so it is safe to bind the source identifier to
        // a new FuncId with the actual ELF symbol name. Deferred global data
        // relocations resolve through this map at finish().
        //
        // Once any body has been emitted, do not silently retarget previously
        // generated call relocations. That uncommon ordering fails closed.
        if let (Some(label), Some(prior)) = (asm_label, self.functions.get(name)) {
            if label != prior.link_name {
                if definition || prior.link_name != name || prior.defined
                    || self.functions.values().any(|entry| entry.defined)
                {
                    return Err(format!(
                        "conflicting assembler linkage name for '{name}' after native code emission"
                    ));
                }
                let composite = prior.ty.composite(ty)
                    .ok_or_else(|| format!("conflicting backend signature for '{name}'"))?;
                let sig = signature(&self.module, &composite)?;
                let id = self.module.declare_function(label, ClLinkage::Import, &sig)
                    .map_err(|e| format!("declaring '{name}' as '{label}': {e}"))?;
                self.functions.insert(name.to_owned(), KnownFunction {
                    id, ty: composite, link_name: label.to_owned(), defined: false,
                });
                return Ok(id);
            }
        }
        let (composite, link_name) = if let Some(known) = self.functions.get_mut(name) {
            if asm_label.is_some_and(|label| label != known.link_name) {
                return Err(format!("conflicting assembler linkage name for '{name}'"));
            }
            let composite = known.ty.composite(ty)
                .ok_or_else(|| format!("conflicting backend signature for '{name}'"))?;
            if definition && known.defined {
                return Err(format!("duplicate backend definition for '{name}'"));
            }
            known.ty = composite.clone();
            if !definition {
                return Ok(known.id);
            }
            // Upgrade the already-referenced import under its retained ELF
            // link label instead of exporting the C source identifier.
            (composite, known.link_name.clone())
        } else {
            (ty.clone(), asm_label.unwrap_or(name).to_owned())
        };
        let linkage = match (linkage, definition) {
            (Linkage::Internal, _) => ClLinkage::Local,
            (_, true) => ClLinkage::Export,
            (_, false) => ClLinkage::Import,
        };
        let sig = signature(&self.module, &composite)?;
        let id = self.module.declare_function(&link_name, linkage, &sig)
            .map_err(|e| format!("declaring '{name}' as '{link_name}': {e}"))?;
        self.functions.insert(name.to_owned(), KnownFunction {
            id, ty: composite, link_name, defined: definition,
        });
        Ok(id)
    }

    /// Discover anonymous static compound literals in a checked initializer
    /// before packing bytes/relocations for the containing global. Each
    /// expression occurrence receives one private data symbol from sema,
    /// independent of identical initializer contents or other declarations.
    fn register_static_compounds(&mut self, expr: &CheckedExpr) -> Result<()> {
        match &expr.kind {
            CheckedExprKind::StaticCompoundLiteral { symbol, initializer } => {
                if !self.data.contains_key(symbol) {
                    self.declare_object(CheckedDecl {
                        symbol_attributes: Default::default(),
                        runtime_bounds: Box::default(),
                        name: symbol.clone(),
                        storage: StorageClass::Static,
                        is_inline: false,
                        ty: expr.ty.clone(),
                        linkage: Linkage::Internal,
                        asm_label: None,
                        initializer: Some((**initializer).clone()),
                        span: Default::default(),
                    })?;
                }
            }
            CheckedExprKind::Initializer(values) => {
                for value in values { self.register_static_compounds(value)?; }
            }
            CheckedExprKind::SparseInitializer(values) => {
                for (_, value) in values { self.register_static_compounds(value)?; }
            }
            CheckedExprKind::DeepInitializer(values) => {
                for (_, value) in values { self.register_static_compounds(value)?; }
            }
            CheckedExprKind::ArrayDecay(inner) |
            CheckedExprKind::Unary(_, inner) |
            CheckedExprKind::Convert(inner) |
            CheckedExprKind::Load(inner) |
            CheckedExprKind::Member(inner, _) =>
                self.register_static_compounds(inner)?,
            CheckedExprKind::Binary(_, left, right) => {
                self.register_static_compounds(left)?;
                self.register_static_compounds(right)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn declare_object(&mut self, decl: CheckedDecl) -> Result<()> {
        if let Some(init) = &decl.initializer {
            self.register_static_compounds(init)?;
        }
        let name = decl.name.clone();
        let mut address_of = None;
        let mut string_address = None;
        let mut aggregate_relocations = Vec::new();
        let initialized = if let Some(init) = &decl.initializer {
            if let Some(bytes) = char_array_initializer_bytes(&decl.ty, init)? {
                Some(bytes)
            } else if let Some(bytes) = static_fp_initializer_bytes(&decl.ty, init)? {
                Some(bytes)
            } else if let Some((bytes, relocations)) =
                static_initializer_bytes(&decl.ty, init)?
            {
                for (offset, source) in relocations {
                    let target = match source {
                        RelocationSource::Object(name, addend) =>
                            RelocationTarget::Object(name, addend),
                        RelocationSource::Literal(bytes, addend) => RelocationTarget::Literal(
                            intern_string(&mut self.module, &mut self.strings, &bytes)?, addend),
                    };
                    aggregate_relocations.push((offset, target));
                }
                Some(bytes)
            } else {
            if !decl.ty.is_integer() && !matches!(decl.ty.unqualified(), CType::Pointer(_)) {
                return Err(format!("global initializer for '{name}' requires scalar support"));
            }
            let value = if matches!(decl.ty.unqualified(), CType::Pointer(_)) {
                // The checker has already validated the null-pointer constant.
                // Address-of-symbol initializers require data relocations.
                let mut integer = init;
                while let CheckedExprKind::Convert(inner) = &integer.kind {
                    integer = inner;
                }
                match mini_c_sema::const_eval::evaluate(integer, Target::default()) {
                    Ok(0) => 0,
                    _ => {
                        match static_relocation_source(init) {
                            Some(RelocationSource::Object(symbol, addend)) => {
                                address_of = Some((symbol, addend));
                                0
                            }
                            Some(RelocationSource::Literal(bytes, addend)) => {
                                let id = intern_string(&mut self.module, &mut self.strings, &bytes)?;
                                string_address = Some((id, addend));
                                0
                            }
                            None => return Err(format!("global initializer for '{name}' requires a null pointer or constant object address")),
                        }
                    }
                }
            } else {
                static_integer_initializer_value(init)
                    .map_err(|e| format!("global initializer for '{name}': {e}"))?
            };
            let size = decl.ty.size_bytes(Target::default())
                .ok_or_else(|| format!("incomplete global object '{name}'"))?;
            let bytes = value.to_le_bytes();
            Some(bytes[..usize::try_from(size).map_err(|_| "oversized global object")?].to_vec())
            }
        } else { None };
        // A block-static pointer/aggregate relocation may be the only use of
        // __func__ (the function body can merely return that static object).
        // Materialize exactly the referenced function's backing array here.
        for symbol in address_of.iter().map(|(symbol, _)| symbol)
            .chain(aggregate_relocations.iter().filter_map(|(_, target)| match target {
                RelocationTarget::Object(symbol, _) => Some(symbol),
                RelocationTarget::Literal(..) => None,
            }))
        {
            if let Some(function_name) = symbol.strip_prefix(".Lmini_c_funcname_") {
                materialize_function_name_data(
                    &mut self.module, &mut self.data, function_name,
                )?;
            }
        }
        let initialized = initialized.map(Vec::into_boxed_slice);
        let writable = !decl.ty.is_const_object();
        let thread_local = decl.storage.is_thread_local();
        let tentative = decl.storage.linkage_storage() != StorageClass::Extern && initialized.is_none();
        if let Some(data) = self.data.get_mut(&name) {
            let Some(composite) = data.ty.composite(&decl.ty) else {
                return Err(format!("conflicting global object declaration '{name}'"));
            };
            if data.linkage != decl.linkage || data.thread_local != thread_local {
                return Err(format!("conflicting global object linkage '{name}'"));
            }
            if data.writable != writable {
                return Err(format!("conflicting global object qualification '{name}'"));
            }
            data.ty = composite;
            if initialized.is_some() && data.initialized.is_some() {
                return Err(format!("duplicate global object definition '{name}'"));
            }
            if initialized.is_some() {
                data.initialized = initialized;
                data.address_of = address_of;
                data.string_address = string_address;
                data.aggregate_relocations = aggregate_relocations;
            }
            data.tentative |= tentative;
            if data.initialized.is_some() || data.tentative {
                let linkage = if data.linkage == Linkage::Internal {
                    ClLinkage::Local
                } else {
                    ClLinkage::Export
                };
                self.module.declare_data(&name, linkage, data.writable, thread_local)
                    .map_err(|e| format!("upgrading global '{name}': {e}"))?;
            }
            return Ok(());
        }
        // A declaration-only external object is undefined in this translation
        // unit. It must remain an import unless a definition appears later.
        let linkage = if decl.linkage == Linkage::Internal {
            ClLinkage::Local
        } else if initialized.is_some() || tentative {
            ClLinkage::Export
        } else {
            ClLinkage::Import
        };
        let id = self.module.declare_data(
            decl.asm_label.as_deref().unwrap_or(&name), linkage, writable, thread_local,
        ).map_err(|e| format!("declaring global '{name}': {e}"))?;
        self.data.insert(name, KnownData {
            id, ty: decl.ty, linkage: decl.linkage, writable, thread_local, initialized,
            address_of, string_address, aggregate_relocations, tentative,
        });
        Ok(())
    }

    /// Imported prototypes are semantically checked as they stream in, but
    /// an external ELF name is committed only before code emission. In glibc
    /// a compatible later declaration may attach GNU __asm__("symbol"), and
    /// registering the earlier source name immediately would mislink calls.
    fn flush_pending_imports(&mut self) -> Result<()> {
        let mut names = self.pending_functions.keys().cloned().collect::<Vec<_>>();
        names.sort();
        for name in names {
            let pending = self.pending_functions.remove(&name).expect("pending import");
            self.declare(&name, &pending.ty, pending.linkage, false,
                Some(pending.link_name.as_str()))?;
        }
        Ok(())
    }

    /// Register declarations and compile one complete checked function.
    pub fn add(&mut self, item: CheckedItem) -> Result<()> {
        // Do not silently emit strong/default-visible symbols for unsupported ELF attributes.
        let attributes = match &item {
            CheckedItem::Declaration(d) => d.symbol_attributes,
            CheckedItem::Function(f) => f.symbol_attributes,
            _ => Default::default(),
        };
        if attributes.has_elf_annotations() {
            return Err("Cranelift does not yet support GNU ELF symbol attributes".into());
        }
        // Type-only declarations have already been checked and emit no
        // storage, ABI signature or memory operation. Keep the checker-owned
        // qualifier intact; any subsequent executable use is checked below.
        if matches!(&item, CheckedItem::Typedef { .. } | CheckedItem::Tag) {
            return Ok(());
        }
        // Unused atomic-qualified function prototypes have no emitted
        // signature. Calls and function-address uses remain checked below;
        // never register an ABI we cannot implement.
        if let CheckedItem::Declaration(decl) = &item {
            if matches!(decl.ty, CType::Function { .. } | CType::VariadicFunction { .. }
                | CType::UnprototypedFunction { .. })
                && item.contains_memory_qualifier(CType::contains_atomic_by_value)
            {
                return Ok(());
            }
        }
        if item.contains_memory_qualifier(unsupported_volatile_type) {
            return Err("volatile aggregate memory accesses are unsupported".into());
        }
        // Checked C11 atomic integer types retain their distinct storage
        // contract through semantic analysis. Do not let ordinary Cranelift
        // loads/stores implement them accidentally; the TypeId atomic
        // backend must receive an explicitly qualified operation first.
        // Opaque pointer transport to atomic pointees is ordinary pointer
        // storage/comparison and does not require atomic lowering.
        if item.contains_memory_qualifier(CType::contains_atomic_by_value) {
            return Err("C11 _Atomic object requires native TypeId atomic lowering; ordinary Cranelift memory access is forbidden".into());
        }
        match item {
            CheckedItem::Typedef { .. } | CheckedItem::Tag => Ok(()),
            CheckedItem::Declaration(decl) => {
                if matches!(decl.ty, CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) {
                    // Header prototypes do not need an emitted ABI signature
                    // until they are used. In particular, glibc stdio.h
                    // declares unused functions with by-value aggregate or
                    // floating-point parameters that this backend cannot yet
                    // lower. The semantic checker has already validated them.
                    //
                    // Do not register a fake signature: an actual call or
                    // function-address reference will fail explicitly because
                    // there is no native declaration. Definitions still go
                    // through define() and must have a supported ABI.
                    match signature(&self.module, &decl.ty) {
                        Ok(_) => {}
                        Err(reason) if reason.starts_with("unsupported SysV aggregate-by-value ABI")
                            || reason.starts_with("unsupported scalar type") => return Ok(()),
                        Err(reason) => return Err(reason),
                    }
                    let name = decl.name.clone();
                    if !decl.is_inline || decl.storage == StorageClass::Extern {
                        self.external_defining_declarations.insert(name.clone());
                    }
                    let link_name = decl.asm_label.unwrap_or_else(|| name.clone());
                    if self.functions.contains_key(&name) {
                        // Previously used or defined imports cannot be renamed;
                        // the backend refuses an incompatible late label.
                        self.declare(&name, &decl.ty, decl.linkage, false,
                            Some(link_name.as_str()))?;
                    } else if let Some(pending) = self.pending_functions.get_mut(&name) {
                        pending.ty = pending.ty.composite(&decl.ty)
                            .ok_or_else(|| format!("conflicting function prototype for '{name}'"))?;
                        pending.link_name = link_name;
                        pending.linkage = decl.linkage;
                    } else {
                        self.pending_functions.insert(name, PendingFunction {
                            ty: decl.ty, link_name, linkage: decl.linkage,
                        });
                    }
                    Ok(())
                } else { self.declare_object(decl) }
            }
            CheckedItem::Function(function) if function.inline_only_candidate => {
                // Calls and addresses may refer to the external definition.
                // Delay only ambiguous inline bodies until all declarations
                // have been seen; a non-inline or extern declaration makes
                // this TU responsible for emitting the external definition.
                self.add(CheckedItem::Declaration(CheckedDecl {
                    symbol_attributes: function.symbol_attributes,
                    runtime_bounds: Box::default(),
                    storage: StorageClass::Default, is_inline: true,
                    name: function.name.clone(), ty: function.signature.clone(),
                    linkage: function.linkage, asm_label: None,
                    initializer: None, span: function.span,
                }))?;
                self.inline_candidates.push(function);
                Ok(())
            }
            CheckedItem::Function(function) => self.define(function),
        }
    }

    fn collect_goto_targets(stmt: &CheckedStmt, targets: &mut Vec<String>) {
        match stmt {
            CheckedStmt::Goto { target } => targets.push(target.clone()),
            CheckedStmt::Label { body, .. } => Self::collect_goto_targets(body, targets),
            CheckedStmt::Block(stmts) => {
                for stmt in stmts {
                    Self::collect_goto_targets(stmt, targets);
                }
            }
            CheckedStmt::If { then, otherwise, .. } => {
                Self::collect_goto_targets(then, targets);
                if let Some(otherwise) = otherwise {
                    Self::collect_goto_targets(otherwise, targets);
                }
            }
            CheckedStmt::While { body, .. } | CheckedStmt::DoWhile { body, .. }
            | CheckedStmt::Switch { body, .. } | CheckedStmt::Case { body, .. }
            | CheckedStmt::Default(body) => Self::collect_goto_targets(body, targets),
            CheckedStmt::For(for_loop) => {
                if let Some(init) = &for_loop.init {
                    Self::collect_goto_targets(init, targets);
                }
                Self::collect_goto_targets(&for_loop.body, targets);
            }
            _ => {}
        }
    }

    /// Preallocate ordinary C label blocks in lexical source order, even when
    /// they are nested in switch arms and their enclosing control constructs
    /// have no ordinary incoming predecessor. Switch case/default labels are
    /// planned separately by the innermost switch.
    fn collect_native_labels(stmt: &CheckedStmt, ordered: &mut Vec<String>) -> Result<()> {
        match stmt {
            CheckedStmt::Label { name, body } => {
                ordered.push(name.clone());
                Self::collect_native_labels(body, ordered)?;
            }
            CheckedStmt::Block(stmts) => {
                for stmt in stmts {
                    Self::collect_native_labels(stmt, ordered)?;
                }
            }
            CheckedStmt::If { then, otherwise, .. } => {
                Self::collect_native_labels(then, ordered)?;
                if let Some(otherwise) = otherwise {
                    Self::collect_native_labels(otherwise, ordered)?;
                }
            }
            CheckedStmt::While { body, .. } | CheckedStmt::DoWhile { body, .. } =>
                Self::collect_native_labels(body, ordered)?,
            CheckedStmt::For(for_loop) => {
                if let Some(init) = &for_loop.init {
                    Self::collect_native_labels(init, ordered)?;
                }
                Self::collect_native_labels(&for_loop.body, ordered)?;
            }
            CheckedStmt::Switch { body, .. } | CheckedStmt::Case { body, .. }
            | CheckedStmt::Default(body) => Self::collect_native_labels(body, ordered)?,
            _ => {}
        }
        Ok(())
    }

    fn native_goto_plan(body: &CheckedStmt) -> Result<(Vec<String>, HashSet<String>)> {
        if !matches!(body, CheckedStmt::Block(_)) {
            return Err("native goto requires a compound function body".into());
        }
        let mut ordered_labels = Vec::new();
        Self::collect_native_labels(body, &mut ordered_labels)?;
        let definitions: HashSet<_> = ordered_labels.iter().cloned().collect();
        let mut targets = Vec::new();
        Self::collect_goto_targets(body, &mut targets);
        let mut referenced = HashSet::new();
        for target in targets {
            if !definitions.contains(&target) {
                return Err(format!("native goto refers to missing checked label '{target}'"));
            }
            referenced.insert(target);
        }
        // Source order is deterministic; hash-map order is not.
        Ok((ordered_labels, referenced))
    }

    /// Report whether a CFG block is reachable from the real function entry.
    /// Synthetic entries used to represent goto/case targets are deliberately
    /// disconnected; lexical fallthrough from them must not make a non-void
    /// function appear to fall off the end.
    fn block_reachable_from_entry(
        function: &ir::Function, entry: ir::Block, target: ir::Block,
    ) -> bool {
        #[cfg(test)]
        CFG_REBUILDS.with(|count| count.set(count.get() + 1));
        let cfg = cranelift_codegen::flowgraph::ControlFlowGraph::with_function(function);
        let mut visited = HashSet::new();
        let mut worklist = vec![entry];
        while let Some(block) = worklist.pop() {
            if !visited.insert(block) { continue; }
            if block == target { return true; }
            worklist.extend(cfg.succ_iter(block));
        }
        false
    }

    /// Register static-duration locals before generating the executable CFG,
    /// even when their lexical declaration is skipped by a goto or branch.
    /// Checked names already refer to these private backing symbols.
    fn register_block_statics(&mut self, stmt: &CheckedStmt) -> Result<()> {
        match stmt {
            CheckedStmt::Decl(decl) if decl.storage == StorageClass::Static => {
                let mut object = decl.clone();
                object.name = object.asm_label.take()
                    .filter(|name| mini_c_sema::is_private_block_static_symbol(name))
                    .ok_or("block-static declaration has no private backing identity")?;
                object.linkage = Linkage::Internal;
                object.runtime_bounds = Box::default();
                self.declare_object(object)?;
            }
            CheckedStmt::Block(stmts) => {
                for stmt in stmts { self.register_block_statics(stmt)?; }
            }
            CheckedStmt::If { then, otherwise, .. } => {
                self.register_block_statics(then)?;
                if let Some(otherwise) = otherwise { self.register_block_statics(otherwise)?; }
            }
            CheckedStmt::While { body, .. } | CheckedStmt::DoWhile { body, .. }
            | CheckedStmt::Switch { body, .. } | CheckedStmt::Case { body, .. }
            | CheckedStmt::Default(body) | CheckedStmt::Label { body, .. } =>
                self.register_block_statics(body)?,
            CheckedStmt::For(for_loop) => {
                if let Some(init) = &for_loop.init { self.register_block_statics(init)?; }
                self.register_block_statics(&for_loop.body)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn define(&mut self, function: CheckedFunction) -> Result<()> {
        let name = function.name.clone();
        let (id, mut ctx) = self.compile_function(function)?;
        self.module.define_function(id, &mut ctx)
            .map_err(|e| format!("compiling '{name}': {e}"))?;
        Ok(())
    }

    /// Lower one checked function to finalized CLIF and declare its module id.
    fn compile_function(
        &mut self, function: CheckedFunction,
    ) -> Result<(FuncId, cranelift_codegen::Context)> {
        // C99 __func__ is a separately addressable, function-scope
        // static const char array, not an interned string literal. Its data
        // object is materialized lazily by address use or a static relocation,
        // so unreferenced functions emit no backing symbol or bytes.
        self.register_block_statics(&function.body)?;
        let (label_names, referenced_labels) = Self::native_goto_plan(&function.body)?;
        // A declaration immediately preceding a definition need not be
        // installed as an import with an obsolete no-prototype ABI.
        let pending = self.pending_functions.remove(&function.name);
        let label = if let Some(pending) = &pending {
            if pending.ty.composite(&function.signature).is_none() {
                return Err(format!("conflicting backend signature for '{}'", function.name));
            }
            Some(pending.link_name.as_str())
        } else { None };
        self.flush_pending_imports()?;
        let id = self.declare(&function.name, &function.signature, function.linkage, true, label)?;
        let mut ctx = self.module.make_context();
        let abi_signature = signature(&self.module, &function.signature)?;
        let fixed_signature = match &function.signature {
            CType::VariadicFunction { params, result } =>
                Some(signature_for_params(&self.module, params, result)?),
            _ => None,
        };
        let fixed_abi_len = fixed_signature.as_ref()
            .map_or(abi_signature.params.len(), |sig| sig.params.len());
        let variadic_usage = fixed_signature.as_ref()
            .map(|sig| abi_register_usage(&sig.params));
        ctx.func.signature = abi_signature;
        ctx.func.name = ir::UserFuncName::user(0, id.as_u32());
        let config = self.module.target_config();
        {
            let mut fb_ctx = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
            let labels = label_names.into_iter()
                .map(|name| (name, builder.create_block()))
                .collect();
            let mut entry_facts = HashMap::new();
            plan_entry_facts(&function.body, &referenced_labels, &mut entry_facts);
            let mut lower = Lower {
                module: &mut self.module, functions: &self.functions,
                vararg_thunks: &mut self.vararg_thunks,
                vararg_refs: HashMap::new(),
                data: &mut self.data,
                strings: &mut self.strings,
                scopes: vec![HashMap::new()], loops: Vec::new(), breaks: Vec::new(),
                switch_labels: Vec::new(), labels, referenced_labels, entry_facts,
                result_ty: match &function.signature {
                    CType::Function { result, .. } |
                    CType::VariadicFunction { result, .. } => result.as_ref().clone(),
                    _ => return Err("function signature expected".into()),
                },
                sret_address: None,
                va_start_state: None,
                memcpy: &mut self.memcpy,
                memset: &mut self.memset,
            };
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            builder.seal_block(entry);
            let params = builder.block_params(entry).to_vec();
            let abi_params = builder.func.signature.params.clone();
            let mut next = 0;
            if returns_in_memory(&lower.result_ty)? {
                lower.sret_address = Some(*params.first()
                    .ok_or("missing hidden SysV sret parameter")?);
                next += 1;
            }
            let (CType::Function { params: source_abi_types, .. } |
                CType::VariadicFunction { params: source_abi_types, .. }) =
                &function.signature else {
                return Err("function signature expected".into());
            };
            for (param, abi_type) in function.params.iter().zip(source_abi_types) {
                if is_aggregate(&param.ty) {
                    lower.bind_storage(&mut builder, &param.name, &param.ty)?;
                    let address = lower.object_address(&mut builder, &param.name)?;
                    if matches!(abi_params.get(next).map(|p| p.purpose),
                        Some(ir::ArgumentPurpose::StructArgument(_)))
                    {
                        // The special Cranelift argument is a pointer into
                        // the incoming stack argument area, not an object
                        // pointer supplied by the C caller in a register.
                        let source = *params.get(next)
                            .ok_or("missing stack-passed struct argument")?;
                        let size = param.ty.size_bytes(Target::default())
                            .ok_or("incomplete stack-passed struct parameter")?;
                        lower.copy_bytes(&mut builder, address, source, size)?;
                        next += 1;
                    } else {
                        let count = aggregate_abi_types(&param.ty)?.len();
                        let values = params.get(next..next + count)
                            .ok_or_else(|| format!("ABI parameter mismatch for '{}'", function.name))?;
                        Lower::store_aggregate_registers(&mut builder, address, &param.ty, values)?;
                        next += count;
                    }
                } else {
                    let value = *params.get(next)
                        .ok_or_else(|| format!("ABI parameter mismatch for '{}'", function.name))?;
                    // An identifier-list definition receives default-promoted
                    // ABI values but its local parameter keeps the declared type.
                    let value = if abi_type.unqualified() != param.ty.unqualified() {
                        Lower::convert(&mut builder, value, abi_type, &param.ty)?
                    } else { value };
                    lower.bind(&mut builder, &param.name, &param.ty, Some(value))?;
                    next += 1;
                }
            }
            if next != fixed_abi_len {
                return Err(format!("ABI parameter mismatch for '{}'", function.name));
            }
            if let Some((gp_used, sse_used)) = variadic_usage {
                let remaining_gp = 6 - gp_used;
                let remaining_sse = 8 - sse_used;
                if params.len() != fixed_abi_len + remaining_gp + remaining_sse + 1 {
                    return Err(format!("variadic ABI parameter mismatch for '{}'", function.name));
                }
                // SysV register save area: six GP slots followed by eight
                // 16-byte SSE slots. Only unconsumed argument registers need
                // populated values; va_arg starts at the post-named offsets.
                let save_slot = builder.create_sized_stack_slot(
                    ir::StackSlotData::new(ir::StackSlotKind::ExplicitSlot, 176, 4));
                let save_base = builder.ins().stack_addr(types::I64, save_slot, 0);
                let mut capture = fixed_abi_len;
                for slot in gp_used..6 {
                    let value = params[capture];
                    capture += 1;
                    let offset = i32::try_from(slot.checked_mul(8)
                        .ok_or("variadic register-save offset overflow")?)
                        .map_err(|_| "variadic register-save offset too large")?;
                    builder.ins().store(ir::MemFlagsData::new(), value, save_base, offset);
                }
                for slot in sse_used..8 {
                    let value = params[capture];
                    capture += 1;
                    let offset = i32::try_from(48 + slot.checked_mul(16)
                        .ok_or("variadic SSE save offset overflow")?)
                        .map_err(|_| "variadic SSE save offset too large")?;
                    builder.ins().store(ir::MemFlagsData::new(), value, save_base, offset);
                }
                let overflow_arg_area = params[capture];
                debug_assert_eq!(capture + 1, params.len());
                lower.va_start_state = Some(VaStartState {
                    gp_offset: i32::try_from(gp_used * 8)
                        .map_err(|_| "variadic GP offset too large")?,
                    fp_offset: i32::try_from(48 + sse_used * 16)
                        .map_err(|_| "variadic FP offset too large")?,
                    reg_save_area: save_base,
                    overflow_arg_area,
                });
            }
            // Parameter objects are initialized before evaluating their saved
            // extents. A later bound can observe an earlier parameter update.
            for param in &function.params {
                for (id,bound) in &param.runtime_bounds {
                    let value=lower.expression(&mut builder,bound)?;
                    lower.bind(&mut builder,&mini_c_sema::vla_bound_name(*id),&bound.ty,Some(value))?;
                }
            }
            let live = lower.statement(&mut builder, &function.body)?;
            if live {
                if lower.result_ty == CType::Void {
                    // A reachable path just returns, and returning in a
                    // disconnected synthetic exit is also valid termination.
                    builder.ins().return_(&[]);
                } else if function.name == "main" {
                    // Reaching the closing brace of C main means return 0;
                    // unreachable synthetic exits can return 0 as well.
                    let zero = builder.ins().iconst(scalar_type(&lower.result_ty)?, 0);
                    builder.ins().return_(&[zero]);
                } else {
                    let end = builder.current_block()
                        .ok_or("native lowering has no current end block")?;
                    if !Self::block_reachable_from_entry(builder.func, entry, end) {
                        // Lowering a dead if/loop/switch around an externally
                        // referenced label can create a syntactically live exit.
                        // Terminate it for Cranelift, but do not treat it as an
                        // actual missing return from the function entry.
                        builder.ins().trap(ir::TrapCode::unwrap_user(1));
                    } else {
                        return Err(format!("function '{}' may reach its end without a return", function.name));
                    }
                }
            }
            builder.seal_all_blocks();
            builder.finalize(config);
        }
        Ok((id, ctx))
    }

    /// Resolve late-completed file-scope tags before final ELF data layout.
    /// This is separate from add() so streaming declarations need not retain
    /// the entire translation unit or update prior checked items.
    pub fn complete_file_object_types(&mut self, checker: &Checker) -> Result<()> {
        for (name, data) in &mut self.data {
            // Private objects for anonymous static compound literals and
            // implicit function-scope __func__ arrays have no source-level
            // global symbol. Their types and initializers were already
            // checked at construction. Do not treat these as undeclared
            // user globals or weaken source-name completeness checks.
            if name.starts_with(".Lmini_c_compound_")
                || mini_c_sema::is_private_block_static_symbol(name)
            { continue; }
            let resolved = checker.completed_global_type(name)
                .ok_or_else(|| format!("missing semantic declaration for global '{name}'"))?;
            data.ty = data.ty.composite(&resolved)
                .ok_or_else(|| format!("conflicting final global object type for '{name}'"))?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>> {
        for function in std::mem::take(&mut self.inline_candidates) {
            if self.external_defining_declarations.contains(&function.name) {
                self.define(function)?;
            }
            // Without an external definition, C99 permits using the external
            // implementation rather than substituting this inline body.
        }
        self.flush_pending_imports()?;
        let payloads: Vec<Option<Box<[u8]>>> = self.data.values_mut()
            .map(|data| data.initialized.take())
            .collect();
        for ((name, data), payload) in self.data.iter().zip(payloads) {
            if payload.is_none() && !data.tentative { continue; }
            let mut desc = DataDescription::new();
            if let Some(bytes) = payload {
                desc.define(bytes);
            } else {
                // File-scope tentative arrays with no bound become one-element
                // arrays if no later declaration provided a complete bound.
                let completed = match &data.ty {
                    CType::Array(element, None) if element.size_bytes(Target::default()).is_some() =>
                        CType::Array(element.clone(), Some(1)),
                    other => other.clone(),
                };
                let size = completed.size_bytes(Target::default())
                    .ok_or_else(|| format!("incomplete global object '{name}'"))?;
                let size = usize::try_from(size).map_err(|_| format!("oversized global object '{name}'"))?;
                if data.writable || data.thread_local {
                    desc.define_zeroinit(size);
                } else {
                    // cranelift-object always puts define_zeroinit in .bss;
                    // read-only zero objects belong in .rodata like GCC.
                    desc.define(vec![0u8; size].into_boxed_slice());
                }
            }
            // Keep global object alignment consistent with stack-object layout.
            // Cranelift expects alignment in bytes, unlike stack-slot log2 alignment.
            let alignment = data.ty.align_bytes(Target::default()).unwrap_or(1);
            desc.set_align(alignment);
            if let Some((symbol, addend)) = &data.address_of {
                if let Some(target) = self.data.get(symbol) {
                    if target.thread_local { return Err("static relocation cannot name thread-local storage".into()); }
                    let gv = self.module.declare_data_in_data(target.id, &mut desc);
                    desc.write_data_addr(0, gv, *addend);
                } else if let Some(target) = self.functions.get(symbol) {
                    if *addend != 0 {
                        return Err(format!("function address for '{name}' cannot have data addend"));
                    }
                    let func = self.module.declare_func_in_data(target.id, &mut desc);
                    desc.write_function_addr(0, func);
                } else {
                    return Err(format!("global initializer for '{name}' refers to unknown symbol '{symbol}'"));
                }
            } else if let Some((string, addend)) = data.string_address {
                let gv = self.module.declare_data_in_data(string, &mut desc);
                desc.write_data_addr(0, gv, addend);
            }
            for (offset, target) in &data.aggregate_relocations {
                match target {
                    RelocationTarget::Object(symbol, addend) => {
                        if let Some(target) = self.data.get(symbol) {
                    if target.thread_local { return Err("static relocation cannot name thread-local storage".into()); }
                            let gv = self.module.declare_data_in_data(target.id, &mut desc);
                            desc.write_data_addr(*offset, gv, *addend);
                        } else if let Some(target) = self.functions.get(symbol) {
                            if *addend != 0 {
                                return Err(format!("function address for '{name}' cannot have data addend"));
                            }
                            let func = self.module.declare_func_in_data(target.id, &mut desc);
                            desc.write_function_addr(*offset, func);
                        } else {
                            return Err(format!("aggregate initializer for '{name}' refers to unknown symbol '{symbol}'"));
                        }
                    }
                    RelocationTarget::Literal(id, addend) => {
                        let gv = self.module.declare_data_in_data(*id, &mut desc);
                        desc.write_data_addr(*offset, gv, *addend);
                    }
                }
            }
            self.module.define_data(data.id, &desc)
                .map_err(|e| format!("defining global '{name}': {e}"))?;
        }
        let mut product = self.module.finish();
        if !self.vararg_thunks.entries.is_empty() {
            let text = product.object.section_id(StandardSection::Text);
            for thunk in std::mem::take(&mut self.vararg_thunks.entries) {
                let wrapper = product.function_symbol(thunk.wrapper);
                let destination = match thunk.target {
                    SysvThunkTarget::Direct(id) => Some(product.function_symbol(id)),
                    _ => None,
                };
                // x86-64: xor eax,eax (0) or mov al,imm8 (1..8), then
                // jmp rel32. Both prologues take two bytes; preserve GP/XMM
                // arguments, stack argument area, return address and alignment.
                // An undefined Cranelift import has Unknown scope in the
                // object writer. Set a concrete local scope before defining
                // the code bytes, as required by object::write.
                product.object.symbol_mut(wrapper).scope = SymbolScope::Compilation;
                let prologue = if thunk.sse_count == 0 {
                    [0x31, 0xc0] // xor eax, eax
                } else {
                    [0xb0, thunk.sse_count] // mov al, imm8
                };
                let mut bytes = prologue.to_vec();
                match thunk.target {
                    SysvThunkTarget::Direct(_) => bytes.extend_from_slice(&[0xe9, 0, 0, 0, 0]),
                    SysvThunkTarget::IndirectRegister(index) => {
                        // SysV integer argument registers: RDI, RSI, RDX, RCX, R8, R9.
                        let code = [7, 6, 2, 1, 0, 1][usize::from(index)];
                        if index >= 4 { bytes.push(0x41); }
                        bytes.extend_from_slice(&[0xff, 0xe0 | code]);
                    }
                    SysvThunkTarget::IndirectStack(offset) => {
                        // jmp [rsp+disp32]; preserve every actual argument.
                        bytes.extend_from_slice(&[0xff, 0xa4, 0x24]);
                        bytes.extend_from_slice(&offset.to_le_bytes());
                    }
                }
                let start = product.object.add_symbol_data(wrapper, text, &bytes, 16);
                if let Some(destination) = destination {
                    product.object.add_relocation(text, Relocation {
                    offset: start + 3,
                    symbol: destination,
                    addend: -4,
                    flags: RelocationFlags::Generic {
                        kind: RelocationKind::PltRelative,
                        encoding: RelocationEncoding::X86Branch,
                        size: 32,
                    },
                    }).map_err(|e| format!("SysV varargs thunk relocation: {e}"))?;
                }
            }
        }
        product.emit().map_err(|e| e.to_string())
    }
}

/// Compile using the same incremental Parser + Checker as the normal driver.
/// The source string is currently buffered; function ASTs are not retained.
/// Preserves parser and type-checker source spans for drivers that map
/// preprocessor line directives back to the original include file.
#[derive(Debug, Clone)]
pub enum CompileError {
    Diagnostic(mini_c_syntax::diag::Diagnostic),
    Backend(String),
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Diagnostic(d) => f.write_str(&d.message),
            Self::Backend(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CompileError {}

pub fn compile_source_diagnostic(source: &str) -> std::result::Result<Vec<u8>, CompileError> {
    compile_source_diagnostic_with_mode(source,mini_c_syntax::parser::GnuExtensions::Enabled)
}

pub fn compile_source_diagnostic_with_mode(source:&str, mode:mini_c_syntax::parser::GnuExtensions)->std::result::Result<Vec<u8>,CompileError> {
    // Keep expression spans off the normal successful compilation path. On a
    // frontend diagnostic, replay with span-aware parsing so every caller sees
    // the offending expression range regardless of warning rechecks.
    match compile_source_diagnostic_inner(source, mode, false) {
        Err(CompileError::Diagnostic(first)) => match compile_source_diagnostic_inner(source, mode, true) {
            Err(error) => Err(error),
            Ok(_) => Err(CompileError::Diagnostic(first)),
        },
        result => result,
    }
}

fn compile_source_diagnostic_inner(
    source:&str, mode:mini_c_syntax::parser::GnuExtensions, expression_spans: bool,
) -> std::result::Result<Vec<u8>,CompileError> {
    let mut parser = if expression_spans {
        Parser::new_with_spans(source)
    } else {
        Parser::new(source)
    }.with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default())
        .map_err(CompileError::Diagnostic)?;
    checker.set_pack_policy(mini_c_syntax::pack::SourcePackPolicy::from_preprocessed(source));
    let mut compiler = Compiler::new().map_err(CompileError::Backend)?;
    while let Some(item) = parser.next_item().map_err(CompileError::Diagnostic)? {
        let checked = checker.check_item(item).map_err(CompileError::Diagnostic)?;
        compiler.add(checked).map_err(CompileError::Backend)?;
    }
    checker.finish_translation_unit().map_err(CompileError::Diagnostic)?;
    compiler.complete_file_object_types(&checker).map_err(CompileError::Backend)?;
    compiler.finish().map_err(CompileError::Backend)
}

/// Compatibility entry point for library callers that need a plain error
/// string instead of structured source diagnostics.
pub fn compile_source(source: &str) -> Result<Vec<u8>> {
    compile_source_diagnostic(source).map_err(|e| e.to_string())
}

#[derive(Clone)]
struct ExternalObject {
    ty: CType,
    linkage: Linkage,
    writable: bool,
    thread_local: bool,
}

#[derive(Clone)]
enum Local {
    /// Stack slot identity, not an SSA stack_addr value tied to a particular
    /// predecessor. Materialize an address at its *use*, after any goto edge.
    Slot(ir::StackSlot),
    /// Block-scope extern binding: no automatic storage, resolve to the
    /// linked object's module-level data identity at each use.
    External(ExternalObject),
}

#[derive(Clone, Copy, Default)]
struct EntryFacts {
    referenced_label: bool,
    active_switch_case: bool,
}

/// Every checked statement node's address is stable for the duration of
/// lowering this immutable function body. The pointer is only an identity key
/// and is never dereferenced.
fn checked_stmt_id(stmt: &CheckedStmt) -> usize {
    stmt as *const CheckedStmt as usize
}

/// Compute once per function whether each statement subtree contains an
/// incoming goto label or a case/default owned by the innermost enclosing
/// switch. A nested switch owns its own case namespace: it does not propagate
/// active_switch_case to an outer query, but its children still receive facts
/// for lowering inside that nested switch.
fn plan_entry_facts(
    stmt: &CheckedStmt,
    referenced_labels: &HashSet<String>,
    facts: &mut HashMap<usize, EntryFacts>,
) -> EntryFacts {
    #[cfg(test)]
    ENTRY_FACT_VISITS.with(|count| count.set(count.get() + 1));
    let mut result = EntryFacts::default();
    match stmt {
        CheckedStmt::Label { name, body } => {
            result.referenced_label = referenced_labels.contains(name);
            let body = plan_entry_facts(body, referenced_labels, facts);
            result.referenced_label |= body.referenced_label;
            result.active_switch_case = body.active_switch_case;
        }
        CheckedStmt::Block(stmts) => {
            for stmt in stmts {
                let child = plan_entry_facts(stmt, referenced_labels, facts);
                result.referenced_label |= child.referenced_label;
                result.active_switch_case |= child.active_switch_case;
            }
        }
        CheckedStmt::If { then, otherwise, .. } => {
            let then = plan_entry_facts(then, referenced_labels, facts);
            result.referenced_label |= then.referenced_label;
            result.active_switch_case |= then.active_switch_case;
            if let Some(otherwise) = otherwise {
                let otherwise = plan_entry_facts(otherwise, referenced_labels, facts);
                result.referenced_label |= otherwise.referenced_label;
                result.active_switch_case |= otherwise.active_switch_case;
            }
        }
        CheckedStmt::While { body, .. } | CheckedStmt::DoWhile { body, .. } => {
            result = plan_entry_facts(body, referenced_labels, facts);
        }
        CheckedStmt::For(for_loop) => {
            if let Some(init) = &for_loop.init {
                let init = plan_entry_facts(init, referenced_labels, facts);
                result.referenced_label |= init.referenced_label;
                result.active_switch_case |= init.active_switch_case;
            }
            let body = plan_entry_facts(&for_loop.body, referenced_labels, facts);
            result.referenced_label |= body.referenced_label;
            result.active_switch_case |= body.active_switch_case;
        }
        CheckedStmt::Switch { body, .. } => {
            let body = plan_entry_facts(body, referenced_labels, facts);
            result.referenced_label = body.referenced_label;
        }
        CheckedStmt::Case { body, .. } | CheckedStmt::Default(body) => {
            let body = plan_entry_facts(body, referenced_labels, facts);
            result.referenced_label = body.referenced_label;
            result.active_switch_case = true;
        }
        _ => {}
    }
    facts.insert(checked_stmt_id(stmt), result);
    result
}

#[derive(Clone, Copy)]
struct VaStartState {
    gp_offset: i32,
    fp_offset: i32,
    reg_save_area: Value,
    overflow_arg_area: Value,
}

struct Lower<'a> {
    module: &'a mut ObjectModule,
    functions: &'a HashMap<String, KnownFunction>,
    vararg_thunks: &'a mut SysvVarargThunks,
    /// Reuse one CLIF FuncRef per interned wrapper within this function.
    vararg_refs: HashMap<FuncId, ir::FuncRef>,
    data: &'a mut BTreeMap<String, KnownData>,
    strings: &'a mut HashMap<Vec<u8>, DataId>,
    scopes: Vec<HashMap<String, Local>>,
    loops: Vec<(ir::Block, ir::Block)>, // (break target, continue target)
    /// Nearest breakable construct: a loop *or* switch. Continue uses loops.
    breaks: Vec<(ir::Block, bool)>, // destination, whether a break may reach it
    /// Maps source case/default node identities to the currently active
    /// switch dispatch's blocks; nested switches push their own scope.
    switch_labels: Vec<HashMap<usize, ir::Block>>,
    /// Preallocated function-scope basic blocks for source labels.
    labels: HashMap<String, ir::Block>,
    /// Only these labels can revive code after an unconditional terminator.
    referenced_labels: HashSet<String>,
    /// Per-statement subtree facts planned once before lowering.
    entry_facts: HashMap<usize, EntryFacts>,
    result_ty: CType,
    /// The caller-owned return object for a MEMORY-class aggregate.
    sret_address: Option<Value>,
    /// Initial SysV register-save/overflow state for va_start in this frame.
    va_start_state: Option<VaStartState>,
    /// Lazily declared libc helpers for copies larger than the inline path.
    memcpy: &'a mut Option<FuncId>,
    memset: &'a mut Option<FuncId>,
}

impl Lower<'_> {
    /// Stack slots use the checker's exact ABI alignment. The x86-64 stack
    /// frame is guaranteed 16-byte alignment; larger alignments need explicit
    /// realignment support rather than an unproven slot alignment.
    fn stack_alignment(ty: &CType) -> Result<u8> {
        let align = ty.align_bytes(Target::default())
            .ok_or("stack object requires complete alignment")?;
        if !align.is_power_of_two() || align > 16 {
            return Err("over-aligned automatic storage requires stack realignment".into());
        }
        Ok(align.trailing_zeros() as u8)
    }

    /// Allocate a stack slot and bind the source name without emitting an
    /// instruction. This also handles declarations skipped by a forward goto:
    /// a later label can still refer to their storage, but no initializer or
    /// synthetic zero store is executed on the bypassed path.
    fn bind_storage(&mut self, b: &mut FunctionBuilder<'_>, name: &str, ty: &CType) -> Result<()> {
        let size = ty.size_bytes(Target::default())
            .ok_or_else(|| format!("M2.5 cannot allocate incomplete or non-object type {ty:?}"))?;
        let size = u32::try_from(size).map_err(|_| "M2.5 stack object exceeds 4GiB")?;
        let slot = b.create_sized_stack_slot(ir::StackSlotData::new(
            ir::StackSlotKind::ExplicitSlot, size, Self::stack_alignment(ty)?,
        ));
        self.scopes.last_mut().expect("scope exists").insert(name.to_owned(), Local::Slot(slot));
        Ok(())
    }

    /// Bind a block-scope extern name in the current lexical scope without
    /// reserving automatic storage. The linked data object is declared lazily
    /// on first use so unused declarations emit no reference; a static local
    /// initializer that already names this object still needs its DataId.
    fn bind_external(&mut self, name: &str, ty: &CType, linkage: Linkage, thread_local: bool) -> Result<()> {
        let external = ExternalObject {
            ty: ty.clone(), linkage,
            writable: !ty.is_const_object(), thread_local,
        };
        let referenced_by_static_data = self.data.values().any(|data| {
            data.address_of.as_ref().is_some_and(|(symbol, _)| symbol == name)
                || data.aggregate_relocations.iter().any(|(_, target)| {
                    matches!(target, RelocationTarget::Object(symbol, _) if symbol == name)
                })
        });
        if referenced_by_static_data {
            self.external_data_id(name, &external)?;
        }
        self.scopes.last_mut().expect("scope exists").insert(name.to_owned(), Local::External(external));
        Ok(())
    }

    /// Resolve a block-scope extern binding to its module-level data identity,
    /// declaring a fresh import only when no file-scope declaration exists.
    fn external_data_id(&mut self, name: &str, external: &ExternalObject) -> Result<(DataId, bool)> {
        if let Some(data) = self.data.get(name) {
            return Ok((data.id, data.thread_local));
        }
        if external.linkage == Linkage::Internal {
            return Err(format!("missing internal definition for '{name}'"));
        }
        let id = self.module.declare_data(
            name, ClLinkage::Import, external.writable, external.thread_local,
        ).map_err(|e| format!("declaring external object '{name}': {e}"))?;
        let thread_local = external.thread_local;
        self.data.insert(name.to_owned(), KnownData {
            id, ty: external.ty.clone(), linkage: external.linkage,
            writable: external.writable, thread_local, initialized: None,
            address_of: None, string_address: None,
            aggregate_relocations: Vec::new(), tentative: false,
        });
        Ok((id, thread_local))
    }

    fn bind(&mut self, b: &mut FunctionBuilder<'_>, name: &str, ty: &CType, value: Option<Value>) -> Result<()> {
        self.bind_storage(b, name, ty)?;
        // Rematerialized in the current block, never inherited across CFG
        // edges from an earlier declaration or parameter block.
        let address = self.object_address(b, name)?;
        if let Some(value) = value {
            b.ins().store(memory_flags(ty), value, address, 0);
        } else if !ty.is_volatile() && !matches!(ty.unqualified(), CType::Array(..) | CType::Struct { .. } | CType::Union { .. }) {
            // Deterministic choice for otherwise-indeterminate scalar locals,
            // not a promise about C uninitialized reads.
            let zero = match ty.unqualified() {
                CType::Floating(FloatRank::Float) =>
                    b.ins().f32const(ir::immediates::Ieee32::with_bits(0)),
                CType::Floating(FloatRank::Double) =>
                    b.ins().f64const(ir::immediates::Ieee64::with_bits(0)),
                _ => b.ins().iconst(scalar_type(ty)?, 0),
            };
            b.ins().store(ir::MemFlagsData::new(), zero, address, 0);
        }
        Ok(())
    }

    /// Pack a C aggregate's exact object bytes into SysV register eightbytes
    /// without reading padding beyond the end of the object.
    /// MEMORY-class arguments remain explicitly unsupported.
    fn load_aggregate_registers(
        b: &mut FunctionBuilder<'_>, address: Value, ty: &CType,
    ) -> Result<Vec<Value>> {
        let abi = aggregate_register_chunks(ty)?;
        let size = ty.size_bytes(Target::default()).ok_or("incomplete ABI aggregate")?;
        let mut result = Vec::with_capacity(abi.len());
        for &(start, reg_ty) in &abi {
            let end = size.min(start + 8);
            if reg_ty == types::F32 || reg_ty == types::F64 {
                let at = i32::try_from(start).map_err(|_| "aggregate SSE register offset overflow")?;
                result.push(b.ins().load(reg_ty, ir::MemFlagsData::new(), address, at));
                continue;
            }
            let mut packed = b.ins().iconst(types::I64, 0);
            let mut offset = start;
            while offset < end {
                let remaining = end - offset;
                let (width, chunk_ty) = if remaining >= 8 { (8, types::I64) }
                    else if remaining >= 4 { (4, types::I32) }
                    else if remaining >= 2 { (2, types::I16) }
                    else { (1, types::I8) };
                let at = i32::try_from(offset).map_err(|_| "aggregate register offset overflow")?;
                let chunk = b.ins().load(chunk_ty, ir::MemFlagsData::new(), address, at);
                let widened = if width == 8 { chunk } else { b.ins().uextend(types::I64, chunk) };
                let shifted = if offset == start { widened } else {
                    b.ins().ishl_imm_s(widened, ((offset - start) * 8) as i64)
                };
                packed = b.ins().bor(packed, shifted);
                offset += width;
            }
            result.push(packed);
        }
        Ok(result)
    }

    /// Unpack GP/SSE eightbytes into a stack-resident C aggregate.
    /// Narrow final chunks are stored without clobbering adjacent objects.
    fn store_aggregate_registers(
        b: &mut FunctionBuilder<'_>, address: Value, ty: &CType, values: &[Value],
    ) -> Result<()> {
        let abi = aggregate_register_chunks(ty)?;
        if values.len() != abi.len() { return Err("aggregate register count mismatch".into()); }
        let size = ty.size_bytes(Target::default()).ok_or("incomplete ABI aggregate")?;
        for (&value, &(start, reg_ty)) in values.iter().zip(abi.iter()) {
            let end = size.min(start + 8);
            if reg_ty == types::F32 || reg_ty == types::F64 {
                if b.func.dfg.value_type(value) != reg_ty {
                    return Err("aggregate SSE register type mismatch".into());
                }
                let at = i32::try_from(start).map_err(|_| "aggregate SSE register offset overflow")?;
                b.ins().store(ir::MemFlagsData::new(), value, address, at);
                continue;
            }
            let mut offset = start;
            while offset < end {
                let remaining = end - offset;
                let (width, chunk_ty) = if remaining >= 8 { (8, types::I64) }
                    else if remaining >= 4 { (4, types::I32) }
                    else if remaining >= 2 { (2, types::I16) }
                    else { (1, types::I8) };
                let shifted = if offset == start { value } else {
                    b.ins().ushr_imm_s(value, ((offset - start) * 8) as i64)
                };
                let narrowed = if width == 8 { shifted } else { b.ins().ireduce(chunk_ty, shifted) };
                let at = i32::try_from(offset).map_err(|_| "aggregate register offset overflow")?;
                b.ins().store(ir::MemFlagsData::new(), narrowed, address, at);
                offset += width;
            }
        }
        Ok(())
    }

    /// Cranelift's StructArgument(size) copies the *rounded* stack size from
    /// its CLIF pointer. Never expose padding beyond the source C object's
    /// allocated bounds: make a padded temporary where necessary.
    fn outgoing_stack_aggregate(
        &mut self, b: &mut FunctionBuilder<'_>, source: Value, ty: &CType,
    ) -> Result<Value> {
        let actual = ty.size_bytes(Target::default())
            .ok_or("incomplete outgoing stack aggregate")?;
        let rounded = stack_aggregate_size(ty)?;
        if actual == u64::from(rounded) { return Ok(source); }
        let slot = b.create_sized_stack_slot(ir::StackSlotData::new(
            ir::StackSlotKind::ExplicitSlot, rounded, Self::stack_alignment(ty)?.max(3),
        ));
        let address = b.ins().stack_addr(types::I64, slot, 0);
        self.copy_bytes(b, address, source, actual)?;
        let zero = b.ins().iconst(types::I8, 0);
        for i in actual..u64::from(rounded) {
            b.ins().store(ir::MemFlagsData::new(), zero, address,
                i32::try_from(i).map_err(|_| "stack aggregate padding exceeds offset range")?);
        }
        Ok(address)
    }

    /// Explicit byte-accurate struct copy. Copying the full representation,
    /// including padding, keeps nested aggregates and pointer fields intact.
    /// Source and destination are evaluated once and are independently
    /// addressable. No aggregate ABI lowering is implied.
    /// Copy a C object. Small copies stay inline; large copies call libc so
    /// source object size never expands into an unbounded instruction stream.
    fn copy_bytes(
        &mut self, b: &mut FunctionBuilder<'_>, dst: Value, src: Value, size: u64,
    ) -> Result<()> {
        if size == 0 || src == dst { return Ok(()); }
        if size > 256 { return self.libc_memcpy(b, dst, src, size); }
        let size = usize::try_from(size).map_err(|_| "struct copy too large")?;
        let mut offset = 0usize;
        while offset < size {
            let remaining = size - offset;
            let (width, ty) = if remaining >= 8 { (8, types::I64) }
                else if remaining >= 4 { (4, types::I32) }
                else if remaining >= 2 { (2, types::I16) }
                else { (1, types::I8) };
            let disp = i32::try_from(offset).map_err(|_| "struct copy offset too large")?;
            let value = b.ins().load(ty, ir::MemFlagsData::new(), src, disp);
            b.ins().store(ir::MemFlagsData::new(), value, dst, disp);
            offset += width;
        }
        Ok(())
    }

    /// Zero a C object with the same small-inline/large-libc split.
    fn zero_bytes(&mut self, b: &mut FunctionBuilder<'_>, dst: Value, size: u64)
        -> Result<()>
    {
        if size == 0 { return Ok(()); }
        if size > 256 { return self.libc_memset(b, dst, size); }
        let size = usize::try_from(size).map_err(|_| "struct zero too large")?;
        let mut offset = 0usize;
        while offset < size {
            let remaining = size - offset;
            let (width, ty) = if remaining >= 8 { (8, types::I64) }
                else if remaining >= 4 { (4, types::I32) }
                else if remaining >= 2 { (2, types::I16) }
                else { (1, types::I8) };
            let value = b.ins().iconst(ty, 0);
            let disp = i32::try_from(offset).map_err(|_| "struct zero offset too large")?;
            b.ins().store(ir::MemFlagsData::new(), value, dst, disp);
            offset += width;
        }
        Ok(())
    }

    /// Initialize an automatic character array from a string literal. The
    /// literal prefix is stored in native chunks; the zero-filled tail uses
    /// the bounded inline/libc bulk-zero path without a padded temporary.
    fn initialize_character_array_string(
        &mut self, b: &mut FunctionBuilder<'_>, address: Value,
        prefix: &[u8], total: u64,
    ) -> Result<()> {
        let prefix_len = u64::try_from(prefix.len())
            .map_err(|_| "string literal exceeds supported array size")?;
        if !prefix.is_empty() {
            Self::store_array_bytes(b, address, prefix)?;
        }
        let tail = total - prefix_len;
        if tail > 0 {
            let tail_address = if prefix_len == 0 {
                address
            } else {
                b.ins().iadd_imm_s(address,
                    i64::try_from(prefix_len)
                        .map_err(|_| "local character-array offset exceeds i64")?)
            };
            self.zero_bytes(b, tail_address, tail)?;
        }
        Ok(())
    }

    fn libc_memcpy(
        &mut self, b: &mut FunctionBuilder<'_>, dst: Value, src: Value, size: u64,
    ) -> Result<()> {
        let id = self.libc_helper("memcpy")?;
        let fref = self.module.declare_func_in_func(id, b.func);
        let size = b.ins().iconst(types::I64, size as i64);
        b.ins().call(fref, &[dst, src, size]);
        Ok(())
    }

    fn libc_memset(&mut self, b: &mut FunctionBuilder<'_>, dst: Value, size: u64)
        -> Result<()>
    {
        let id = self.libc_helper("memset")?;
        let fref = self.module.declare_func_in_func(id, b.func);
        let zero = b.ins().iconst(types::I32, 0);
        let size = b.ins().iconst(types::I64, size as i64);
        b.ins().call(fref, &[dst, zero, size]);
        Ok(())
    }

    fn libc_helper(&mut self, name: &str) -> Result<FuncId> {
        let slot: &mut Option<FuncId> = match name {
            "memcpy" => &mut *self.memcpy,
            "memset" => &mut *self.memset,
            _ => return Err(format!("unknown libc helper {name}")),
        };
        if let Some(id) = *slot { return Ok(id); }
        let mut sig = self.module.make_signature();
        sig.params.push(AbiParam::new(types::I64));
        sig.params.push(AbiParam::new(if name == "memset" { types::I32 } else { types::I64 }));
        sig.params.push(AbiParam::new(types::I64));
        sig.returns.push(AbiParam::new(types::I64));
        let id = self.module.declare_function(name, ClLinkage::Import, &sig)
            .map_err(|e| format!("declaring libc {name}: {e}"))?;
        *slot = Some(id);
        Ok(id)
    }

    /// Initialize a checked subobject. A bit-field leaf is a masked write
    /// into its shared 32-bit unit, preserving preceding field values.
    fn initialize_subobject(
        &mut self, b: &mut FunctionBuilder<'_>, address: Value,
        ty: &CType, init: &CheckedExpr,
        bits: Option<mini_c_sema::types::BitField>,
    ) -> Result<()> {
        if let Some(info) = bits {
            let value = self.expression(b, init)?;
            let signed = matches!(ty.unqualified(),
                CType::Integer { unsigned: false, .. });
            let unit_bits = match ty.unqualified() {
                CType::Integer { rank, .. } =>
                    u8::try_from(Target::default().bits(*rank))
                        .map_err(|_| "bit-field allocation unit too wide")?,
                _ => return Err("bit-field requires an integer base type".into()),
            };
            Self::store_bit_field(b, address, value, (info.shift, info.width, signed, unit_bits), (memory_flags(ty), (0, unit_bits)), None);
            Ok(())
        } else {
            self.initialize_object(b, address, ty, init)
        }
    }

    /// Recursively initialize a stack aggregate, including zero-filling all
    /// omitted fields and padding before writing explicit elements.
    fn initialize_object(
        &mut self, b: &mut FunctionBuilder<'_>, address: Value,
        ty: &CType, initializer: &CheckedExpr,
    ) -> Result<()> {
        if matches!(&initializer.kind, CheckedExprKind::Initializer(_) | CheckedExprKind::SparseInitializer(_)) {
            if let CType::Struct { members, .. } = ty.unqualified() {
                if members.iter().all(|m| m.bit_field.is_none() && scalar_type(&m.ty).is_ok()) {
                    let mut entries = std::collections::BTreeMap::new();
                    visit_initializer_entries(initializer, |path, value| {
                        let [index] = path else { return Err("invalid flat record initializer path".into()); };
                        entries.insert(*index, value);
                        Ok(())
                    })?;
                    for (index, member) in members.iter().enumerate() {
                        let machine_ty = scalar_type(&member.ty)?;
                        let value = if let Some(value) = entries.get(&index) {
                            self.expression(b, value)?
                        } else if machine_ty == types::F32 {
                            b.ins().f32const(ir::immediates::Ieee32::with_bits(0))
                        } else if machine_ty == types::F64 {
                            b.ins().f64const(ir::immediates::Ieee64::with_bits(0))
                        } else {
                            b.ins().iconst(machine_ty, 0)
                        };
                        let offset = i64::try_from(member.offset).map_err(|_| "oversized member offset")?;
                        let addr = b.ins().iadd_imm_s(address, offset);
                        let flags = memory_flags(&member.ty).with_volatile(ty.is_volatile() || member.ty.is_volatile());
                        b.ins().store(flags, value, addr, 0);
                    }
                    return Ok(());
                }
            }
        }
        check_aggregate_access(ty)?;
        if matches!(ty.unqualified(), CType::Array(..) | CType::VariableArray(..))
            && has_volatile_storage(ty) && !volatile_array_element(ty)
        {
            return Err("volatile aggregate memory accesses are unsupported".into());
        }
        if matches!(ty.unqualified(), CType::Array(..) | CType::VariableArray(..))
            && volatile_array_element(ty)
        {
            return self.initialize_volatile_array(b, address, ty, initializer);
        }
        if let Some((prefix, total)) = char_array_initializer_prefix(ty, initializer)? {
            return self.initialize_character_array_string(b, address, prefix, total);
        }
        if matches!(&initializer.kind, CheckedExprKind::Initializer(_) |
            CheckedExprKind::SparseInitializer(_) | CheckedExprKind::DeepInitializer(_))
        {
            let size = ty.size_bytes(Target::default())
                .ok_or("incomplete aggregate initializer")?;
            self.zero_bytes(b, address, size)?;
            visit_initializer_entries(initializer, |path, value| {
                let (element, offset, bits) = initializer_subobject(ty, path)?;
                let offset = i64::try_from(offset)
                    .map_err(|_| "initializer offset exceeds i64")?;
                let addr = b.ins().iadd_imm_s(address, offset);
                self.initialize_subobject(b, addr, &element, value, bits)
            })?;
            return Ok(());
        }
        let value = self.expression(b, initializer)?;
        if matches!(ty.unqualified(), CType::Struct { .. } | CType::Union { .. }) {
            let size = ty.size_bytes(Target::default())
                .ok_or("incomplete struct initializer")?;
            self.copy_bytes(b, address, value, size)
        } else {
            b.ins().store(memory_flags(ty), value, address, 0);
            Ok(())
        }
    }

    /// Store each scalar element exactly once, including implicit zeros.
    /// Zero runs are emitted as loops rather than unrolling large arrays.
    fn initialize_volatile_array(
        &mut self, b: &mut FunctionBuilder<'_>, address: Value,
        ty: &CType, init: &CheckedExpr,
    ) -> Result<()> {
        let mut leaf = ty;
        while let CType::Array(element, _) = leaf.unqualified() { leaf = element; }
        let machine_ty = scalar_type(leaf)?;
        let width = leaf.size_bytes(Target::default()).ok_or("incomplete array element")?;
        let size = ty.size_bytes(Target::default()).ok_or("incomplete volatile array")?;
        let flags = memory_flags(leaf);
        let mut entries = std::collections::BTreeMap::new();
        collect_array_init(ty, init, 0, &mut entries)?;
        let mut cursor = 0u64;
        for (offset, entry) in entries {
            if offset < cursor || offset % width != 0 ||
                offset.checked_add(width).is_none_or(|end| end > size)
            {
                return Err("invalid volatile array initializer offset".into());
            }
            Self::zero_volatile_elements(b, address, cursor, offset, width, machine_ty, flags)?;
            let value = match entry {
                ArrayInitValue::Expr(expr) => self.expression(b, expr)?,
                ArrayInitValue::Byte(byte) => b.ins().iconst(machine_ty, i64::from(byte)),
            };
            let at = b.ins().iadd_imm_s(address,
                i64::try_from(offset).map_err(|_| "array offset exceeds i64")?);
            b.ins().store(flags, value, at, 0);
            cursor = offset + width;
        }
        Self::zero_volatile_elements(b, address, cursor, size, width, machine_ty, flags)
    }

    fn zero_volatile_elements(
        b: &mut FunctionBuilder<'_>, address: Value, start: u64, end: u64,
        width: u64, ty: ir::Type, flags: ir::MemFlagsData,
    ) -> Result<()> {
        if start == end { return Ok(()); }
        let start = i64::try_from(start).map_err(|_| "array offset exceeds i64")?;
        let end = i64::try_from(end).map_err(|_| "array offset exceeds i64")?;
        let zero = match ty {
            types::F32 => b.ins().f32const(ir::immediates::Ieee32::with_bits(0)),
            types::F64 => b.ins().f64const(ir::immediates::Ieee64::with_bits(0)),
            _ => b.ins().iconst(ty, 0),
        };
        let offset = b.ins().iconst(types::I64, start);
        if end - start == width as i64 {
            let at = b.ins().iadd(address, offset);
            b.ins().store(flags, zero, at, 0);
            return Ok(());
        }
        let cursor = b.declare_var(types::I64);
        b.def_var(cursor, offset);
        let body = b.create_block();
        let done = b.create_block();
        b.ins().jump(body, &[]);
        b.switch_to_block(body);
        let offset = b.use_var(cursor);
        let at = b.ins().iadd(address, offset);
        b.ins().store(flags, zero, at, 0);
        let next = b.ins().iadd_imm_s(offset, width as i64);
        b.def_var(cursor, next);
        let more = b.ins().icmp_imm_s(IntCC::UnsignedLessThan, next, end);
        b.ins().brif(more, body, &[], done, &[]);
        b.switch_to_block(done);
        Ok(())
    }

    fn store_array_bytes(
        b: &mut FunctionBuilder<'_>, address: Value, bytes: &[u8]
    ) -> Result<()> {
        let mut offset = 0usize;
        while offset < bytes.len() {
            let remaining = bytes.len() - offset;
            let (width, ty) = if remaining >= 8 { (8, types::I64) }
                else if remaining >= 4 { (4, types::I32) }
                else if remaining >= 2 { (2, types::I16) }
                else { (1, types::I8) };
            let mut packed = [0u8; 8];
            packed[..width].copy_from_slice(&bytes[offset..offset + width]);
            let value = b.ins().iconst(ty, i64::from_le_bytes(packed));
            let displacement = i32::try_from(offset)
                .map_err(|_| "local character-array initializer exceeds addressable offset")?;
            b.ins().store(ir::MemFlagsData::new(), value, address, displacement);
            offset += width;
        }
        Ok(())
    }

    fn object_address(&mut self, b: &mut FunctionBuilder<'_>, name: &str) -> Result<Value> {
        let external = if let Some(local) = self.scopes.iter().rev().find_map(|scope| scope.get(name)) {
            match local {
                Local::Slot(slot) =>
                    return Ok(b.ins().stack_addr(types::I64, *slot, 0)),
                Local::External(external) => Some(external.clone()),
            }
        } else { None };
        let (data_id, thread_local) = if let Some(data) = self.data.get(name) {
            (data.id, data.thread_local)
        } else if let Some(function_name) = name.strip_prefix(".Lmini_c_funcname_") {
            materialize_function_name_data(self.module, self.data, function_name)?;
            let data = self.data.get(name).expect("materialized C99 __func__ object");
            (data.id, data.thread_local)
        } else if let Some(external) = external {
            self.external_data_id(name, &external)?
        } else {
            return Err(format!("unresolved variable '{name}'"));
        };
        let gv = self.module.declare_data_in_func(data_id, b.func);
        // ELF general-dynamic TLS computes this thread's address at the
        // access site; a normal symbol_value would address the wrong object.
        Ok(if thread_local { b.ins().tls_value(types::I64, gv) }
            else { b.ins().symbol_value(types::I64, gv) })
    }

    /// Native type matching a checked C bit-field allocation unit.
    fn bit_field_unit(unit_bits: u8) -> ir::Type {
        match unit_bits {
            8 => types::I8,
            16 => types::I16,
            32 => types::I32,
            64 => types::I64,
            _ => unreachable!("checker only admits byte, short, int, long bit-field units"),
        }
    }

    /// Load within the declared base-type unit and sign-extend from the
    /// bit-field's value width, without accessing neighboring storage units.
    fn load_bit_field(
        b: &mut FunctionBuilder<'_>, address: Value,
        shift: u8, width: u8, signed: bool, unit_bits: u8,
        access: (ir::MemFlagsData, (i32, u8)),
    ) -> Value {
        let raw = Self::read_bit_field_unit(b, address, unit_bits, access.0, access.1);
        Self::extract_bit_field(b, raw, shift, width, signed, unit_bits)
    }

    fn extract_bit_field(
        b: &mut FunctionBuilder<'_>, raw: Value,
        shift: u8, width: u8, signed: bool, unit_bits: u8,
    ) -> Value {
        let shifted = if shift == 0 { raw } else {
            b.ins().ushr_imm_s(raw, i64::from(shift))
        };
        let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
        let value = b.ins().band_imm_s(shifted, mask as i64);
        if signed && width < unit_bits {
            let pad = i64::from(unit_bits - width);
            let high = b.ins().ishl_imm_s(value, pad);
            b.ins().sshr_imm_s(high, pad)
        } else {
            value
        }
    }

    /// Masked RMW within a field's 8/16/32/64-bit allocation unit; return
    /// the narrowed logical value (including sign-extension for signed fields).
    fn store_bit_field(
        b: &mut FunctionBuilder<'_>, address: Value, value: Value,
        details: (u8, u8, bool, u8),
        access: (ir::MemFlagsData, (i32, u8)), prior: Option<Value>,
    ) -> Value {
        let (shift, width, signed, unit_bits) = details;
        let (flags, window) = access;
        let mask = if width == 64 { u64::MAX } else { (1u64 << width) - 1 };
        let word_mask = mask << shift;
        let old = prior.unwrap_or_else(|| Self::read_bit_field_unit(b, address, unit_bits, flags, window));
        let cleared = b.ins().band_imm_s(old, (!word_mask) as i64);
        let truncated = b.ins().band_imm_s(value, mask as i64);
        let shifted = if shift == 0 { truncated } else {
            b.ins().ishl_imm_s(truncated, i64::from(shift))
        };
        let packed = b.ins().bor(cleared, shifted);
        let (delta, access_bits) = window;
        let packed = if delta == 0 { packed } else { b.ins().ushr_imm_s(packed, i64::from(delta) * 8) };
        let packed = if access_bits < unit_bits { b.ins().ireduce(Self::bit_field_unit(access_bits), packed) } else { packed };
        b.ins().store(flags, packed, address, delta);
        if signed && width < unit_bits {
            let pad = i64::from(unit_bits - width);
            let high = b.ins().ishl_imm_s(truncated, pad);
            b.ins().sshr_imm_s(high, pad)
        } else {
            truncated
        }
    }

    // (byte displacement, memory width). Prefer the declared allocation
    // unit, but never touch an ordinary neighboring struct member.
    fn bit_field_window(expr: &CheckedExpr) -> Result<(i32, u8)> {
        let CheckedExprKind::BitFieldMember(base, offset, shift, width) = &expr.kind else {
            return Err("expected bit-field".into());
        };
        let (_, _, _, bits) = Self::bit_field_details(expr).ok_or("invalid bit-field")?;
        if !expr.ty.is_volatile() { return Ok((0, bits)); }
        let CType::Struct { members, size, .. } = base.ty.unqualified() else {
            return Ok((0, bits));
        };
        for bytes in [8u64, 4, 2, 1] {
            if bytes > u64::from(bits / 8) { continue; }
            for delta in 0..=u64::from(bits / 8)-bytes {
                if delta * 8 > u64::from(*shift)
                    || (delta + bytes) * 8 < u64::from(*shift) + u64::from(*width) { continue; }
                let begin = offset + delta;
                let end = begin + bytes;
                if end > *size { continue; }
                if members.iter().any(|m| m.bit_field.is_none() && m.offset < end
                    && m.offset.saturating_add(m.ty.size_bytes(Target::default()).unwrap_or(0)) > begin) { continue; }
                return Ok((delta as i32, (bytes * 8) as u8));
            }
        }
        Err("volatile bit-field has no safe single access window".into())
    }

    fn read_bit_field_unit(b: &mut FunctionBuilder<'_>, address: Value,
        bits: u8, flags: ir::MemFlagsData, window: (i32, u8)) -> Value {
        let (delta, access_bits) = window;
        let raw = b.ins().load(Self::bit_field_unit(access_bits), flags, address, delta);
        let raw = if access_bits < bits { b.ins().uextend(Self::bit_field_unit(bits), raw) } else { raw };
        if delta == 0 { raw } else { b.ins().ishl_imm_s(raw, i64::from(delta) * 8) }
    }

    fn bit_field_details(expr: &CheckedExpr) -> Option<(u8, u8, bool, u8)> {
        let CheckedExprKind::BitFieldMember(_, _, shift, width) = &expr.kind else {
            return None;
        };
        let (signed, unit_bits) = match expr.ty.unqualified() {
            CType::Integer { rank, unsigned } =>
                (!unsigned, u8::try_from(Target::default().bits(*rank)).ok()?),
            _ => return None,
        };
        Some((*shift, *width, signed, unit_bits))
    }

    fn place(&mut self, b: &mut FunctionBuilder<'_>, expr: &CheckedExpr) -> Result<Value> {
        // Select a safe access window for volatile bit-fields. The logical
        // value retains its declared integer type; only memory width changes.
        if let CheckedExprKind::BitFieldMember(..) = &expr.kind {
            if expr.ty.is_volatile() {
                Self::bit_field_window(expr)?;
            }
        }
        match &expr.kind {
            CheckedExprKind::Name(name) => self.object_address(b, name),
            CheckedExprKind::StaticCompoundLiteral { .. } =>
                Err("file-scope compound literal cannot become an automatic stack object".into()),
            CheckedExprKind::CompoundLiteral(initializer) => {
                // The C99 object is addressable for the entire enclosing
                // block. Allocate one fixed stack slot at this expression
                // site, then execute its initializer at each evaluation;
                // use site-local stack_addr so no CFG edge reuses an SSA
                // address defined in a different predecessor block.
                let size = expr.ty.size_bytes(Target::default())
                    .ok_or("compound literal requires complete object type")?;
                let size = u32::try_from(size)
                    .map_err(|_| "compound literal stack object exceeds 4GiB")?;
                let slot = b.create_sized_stack_slot(ir::StackSlotData::new(
                    ir::StackSlotKind::ExplicitSlot, size, Self::stack_alignment(&expr.ty)?,
                ));
                let address = b.ins().stack_addr(types::I64, slot, 0);
                self.initialize_object(b, address, &expr.ty, initializer)?;
                Ok(address)
            }
            CheckedExprKind::Member(base, offset) |
            CheckedExprKind::BitFieldMember(base, offset, ..) => {
                // Every aggregate value is represented by the address of its
                // temporary/result object. Calls were only the first such
                // producer; conditionals, commas and assignments use the same
                // representation and must select members the same way.
                let address = if is_aggregate(&base.ty)
                    && base.category != Category::LValue {
                    self.expression(b, base)?
                } else {
                    self.place(b, base)?
                };
                let offset = i64::try_from(*offset)
                    .map_err(|_| "struct member offset exceeds supported address range")?;
                Ok(b.ins().iadd_imm_s(address, offset))
            }
            CheckedExprKind::StringLiteral(bytes) => {
                let id = intern_string(self.module, self.strings, bytes)?;
                let gv = self.module.declare_data_in_func(id, b.func);
                Ok(b.ins().symbol_value(types::I64, gv))
            }
            CheckedExprKind::Unary(UnOp::Deref, pointer) => self.expression(b, pointer),
            _ => Err("M2.5 expected an addressable local or dereference".into()),
        }
    }

    fn integer_value(&mut self, b: &mut FunctionBuilder<'_>, expr: &CheckedExpr) -> Result<Value> {
        if !expr.ty.is_integer() {
            return Err(format!("M2.5 integer expression expected, got {:?}", expr.ty));
        }
        self.expression(b, expr)
    }

    fn condition(&mut self, b: &mut FunctionBuilder<'_>, expr: &CheckedExpr) -> Result<Value> {
        if !expr.ty.is_scalar() {
            return Err(format!("M2.5 scalar condition expected, got {:?}", expr.ty));
        }
        let value = self.expression(b, expr)?;
        let ty = b.func.dfg.value_type(value);
        let cond = if ty == types::F32 || ty == types::F64 {
            let zero = if ty == types::F32 {
                b.ins().f32const(ir::immediates::Ieee32::with_bits(0))
            } else {
                b.ins().f64const(ir::immediates::Ieee64::with_bits(0))
            };
            // NaN converts to true in a C scalar condition.
            b.ins().fcmp(FloatCC::NotEqual, value, zero)
        } else {
            let zero = b.ins().iconst(ty, 0);
            b.ins().icmp(IntCC::NotEqual, value, zero)
        };
        Ok(cond)
    }

    fn boolean(b: &mut FunctionBuilder<'_>, value: Value) -> Value {
        let one = b.ins().iconst(types::I32, 1);
        let zero = b.ins().iconst(types::I32, 0);
        b.ins().select(value, one, zero)
    }

    /// C floating arithmetic and comparisons, including unordered != for NaNs.
    fn float_binary(b: &mut FunctionBuilder<'_>, op: BinOp, left: Value, right: Value) -> Result<Value> {
        match op {
            BinOp::Add => Ok(b.ins().fadd(left, right)),
            BinOp::Sub => Ok(b.ins().fsub(left, right)),
            BinOp::Mul => Ok(b.ins().fmul(left, right)),
            BinOp::Div => Ok(b.ins().fdiv(left, right)),
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let cc = match op {
                    BinOp::Eq => FloatCC::Equal,
                    BinOp::Ne => FloatCC::NotEqual,
                    BinOp::Lt => FloatCC::LessThan,
                    BinOp::Le => FloatCC::LessThanOrEqual,
                    BinOp::Gt => FloatCC::GreaterThan,
                    BinOp::Ge => FloatCC::GreaterThanOrEqual,
                    _ => unreachable!(),
                };
                let flag = b.ins().fcmp(cc, left, right);
                Ok(Self::boolean(b, flag))
            }
            _ => Err("floating-point operation is unsupported".into()),
        }
    }

    fn convert(b: &mut FunctionBuilder<'_>, value: Value, from: &CType, to: &CType) -> Result<Value> {
        let src_ty = scalar_type(from)?;
        let dst_ty = scalar_type(to)?;
        let src_fp = src_ty == types::F32 || src_ty == types::F64;
        let dst_fp = dst_ty == types::F32 || dst_ty == types::F64;
        // _Bool conversion normalizes all nonzero values, including FP NaNs.
        if matches!(to.unqualified(), CType::Integer { rank: IntRank::Bool, .. }) {
            let nonzero = if src_fp {
                let zero = if src_ty == types::F32 {
                    b.ins().f32const(ir::immediates::Ieee32::with_bits(0))
                } else {
                    b.ins().f64const(ir::immediates::Ieee64::with_bits(0))
                };
                b.ins().fcmp(FloatCC::NotEqual, value, zero)
            } else {
                b.ins().icmp_imm_s(IntCC::NotEqual, value, 0)
            };
            let one = b.ins().iconst(types::I8, 1);
            let zero = b.ins().iconst(types::I8, 0);
            return Ok(b.ins().select(nonzero, one, zero));
        }
        if src_ty == dst_ty { return Ok(value); }
        if src_fp && dst_fp {
            return Ok(if src_ty == types::F32 {
                b.ins().fpromote(types::F64, value)
            } else {
                b.ins().fdemote(types::F32, value)
            });
        }
        if src_fp {
            let target = if dst_ty.bits() < 32 { types::I32 } else { dst_ty };
            let unsigned = matches!(to.unqualified(), CType::Integer { unsigned: true, .. });
            let converted = if unsigned {
                b.ins().fcvt_to_uint(target, value)
            } else {
                b.ins().fcvt_to_sint(target, value)
            };
            return Ok(if target == dst_ty { converted } else { b.ins().ireduce(dst_ty, converted) });
        }
        if dst_fp {
            let signed = matches!(from.unqualified(), CType::Integer { unsigned: false, .. });
            let widened = if src_ty.bits() < 32 {
                if signed { b.ins().sextend(types::I32, value) }
                else { b.ins().uextend(types::I32, value) }
            } else { value };
            return Ok(if signed {
                b.ins().fcvt_from_sint(dst_ty, widened)
            } else {
                b.ins().fcvt_from_uint(dst_ty, widened)
            });
        }
        if src_ty.bits() < dst_ty.bits() {
            let signed = matches!(from.unqualified(), CType::Integer { unsigned: false, .. });
            Ok(if signed { b.ins().sextend(dst_ty, value) } else { b.ins().uextend(dst_ty, value) })
        } else {
            Ok(b.ins().ireduce(dst_ty, value))
        }
    }

    /// Byte displacement shared by ordinary pointer arithmetic and pointer
    /// compound assignments. Both call sites evaluate their operands once.
    fn pointer_displacement(
        &mut self, b: &mut FunctionBuilder<'_>, raw_index: Value,
        offset_ty: &CType, element: &CType,
    ) -> Result<Value> {
        let index = if b.func.dfg.value_type(raw_index) == types::I64 {
            raw_index
        } else if matches!(offset_ty, CType::Integer { unsigned: true, .. }) {
            b.ins().uextend(types::I64, raw_index)
        } else {
            b.ins().sextend(types::I64, raw_index)
        };
        let scale = self.object_size(b, element)?;
        Ok(b.ins().imul(index, scale))
    }

    /// Materialize a fixed or declaration-time saved array stride.
    fn object_size(&mut self, b: &mut FunctionBuilder<'_>, ty: &CType) -> Result<Value> {
        if let Some(size) = ty.size_bytes(Target::default()) {
            return Ok(b.ins().iconst(types::I64, size as i64));
        }
        let (element, count) = match ty.unqualified() {
            CType::VariableArray(element, id) => {
                let address = self.object_address(b, &mini_c_sema::vla_bound_name(*id))?;
                let count = b.ins().load(types::I64, ir::MemFlagsData::new(), address, 0);
                (element, count)
            }
            CType::Array(element, Some(count)) =>
                (element, b.ins().iconst(types::I64, *count as i64)),
            _ => return Err("pointer arithmetic requires sized element".into()),
        };
        let stride = self.object_size(b, element)?;
        Ok(b.ins().imul(count, stride))
    }

    fn pointer_offset(
        &mut self, b: &mut FunctionBuilder<'_>, op: BinOp,
        pointer: &CheckedExpr, offset: &CheckedExpr,
    ) -> Result<Value> {
        let CType::Pointer(element) = &pointer.ty else {
            return Err("malformed checked pointer arithmetic".into());
        };
        let base = self.expression(b, pointer)?;
        let raw_index = self.integer_value(b, offset)?;
        let displacement = self.pointer_displacement(
            b, raw_index, &offset.ty, element.as_ref())?;
        Ok(match op {
            BinOp::Add => b.ins().iadd(base, displacement),
            BinOp::Sub => b.ins().isub(base, displacement),
            _ => return Err("invalid checked pointer operator".into()),
        })
    }

    fn short_circuit(&mut self, b: &mut FunctionBuilder<'_>, op: BinOp, left: &CheckedExpr, right: &CheckedExpr) -> Result<Value> {
        let first = self.condition(b, left)?;
        let rhs_block = b.create_block();
        let shortcut = b.create_block();
        let join = b.create_block();
        let var = b.declare_var(types::I32);
        if op == BinOp::And {
            b.ins().brif(first, rhs_block, &[], shortcut, &[]);
        } else {
            b.ins().brif(first, shortcut, &[], rhs_block, &[]);
        }
        b.switch_to_block(shortcut);
        let v = b.ins().iconst(types::I32, i64::from(op == BinOp::Or));
        b.def_var(var, v);
        b.ins().jump(join, &[]);
        b.switch_to_block(rhs_block);
        let rhs = self.condition(b, right)?;
        let rhs = Self::boolean(b, rhs);
        b.def_var(var, rhs);
        b.ins().jump(join, &[]);
        b.switch_to_block(join);
        Ok(b.use_var(var))
    }

    /// Lower PEXT/PDEP for a compile-time constant control mask. Identity
    /// and zero masks avoid work; sparse masks use an unrolled set-bit walk;
    /// denser masks use the bounded CFG loop to keep IR size constant.
    fn lower_constant_mask_bitmanip(
        b: &mut FunctionBuilder<'_>, kind: BitManipKind, bits: u8,
        source: Value, control: u64,
    ) -> Result<Value> {
        let ty=match bits {32=>types::I32,64=>types::I64,
            _=>return Err("unsupported bit manipulation width".into())};
        let limit=bitmanip_width_mask(bits);
        let control=control&limit;
        if control==0 { return Ok(b.ins().iconst(ty,0)); }
        if control==limit { return Ok(source); }
        if control.count_ones()>8 {
            let control_value=b.ins().iconst(ty,control as i64);
            return Self::lower_variable_mask_bitmanip(
                b, kind, ty, source, control_value);
        }
        let zero=b.ins().iconst(ty,0);
        let mut out=zero;
        let mut cursor=1u64;
        let mut remaining=control;
        while remaining!=0 {
            let lowest=remaining.isolate_lowest_one();
            let (probe_bit,dest_bit)=match kind {
                BitManipKind::Pext => (lowest,cursor),
                BitManipKind::Pdep => (cursor,lowest),
                _=>return Err("bit manipulation kind mismatch".into()),
            };
            let probe=b.ins().iconst(ty,probe_bit as i64);
            let selected=b.ins().band(source,probe);
            let set=b.ins().icmp(IntCC::NotEqual,selected,zero);
            let dest=b.ins().iconst(ty,dest_bit as i64);
            let contribution=b.ins().select(set,dest,zero);
            out=b.ins().bor(out,contribution);
            cursor <<= 1;
            remaining &= remaining - 1;
        }
        Ok(out)
    }

    /// Lower PEXT/PDEP for an arbitrary runtime control mask with one
    /// set-bit loop. Every source/control operand is evaluated once; the
    /// emitted CLIF size is independent of the target bit width.
    fn lower_variable_mask_bitmanip(
        b: &mut FunctionBuilder<'_>, kind: BitManipKind, ty: ir::Type,
        source: Value, control: Value,
    ) -> Result<Value> {
        let zero=b.ins().iconst(ty,0);
        let one=b.ins().iconst(ty,1);
        let out_var=b.declare_var(ty);
        let cursor_var=b.declare_var(ty);
        let control_var=b.declare_var(ty);
        b.def_var(out_var,zero);
        b.def_var(cursor_var,one);
        b.def_var(control_var,control);
        let header=b.create_block();
        let step=b.create_block();
        let done=b.create_block();
        b.ins().jump(header,&[]);
        b.switch_to_block(header);
        let remaining=b.use_var(control_var);
        let more=b.ins().icmp(IntCC::NotEqual,remaining,zero);
        b.ins().brif(more,step,&[],done,&[]);
        b.switch_to_block(step);
        let neg=b.ins().ineg(remaining);
        let lowest=b.ins().band(remaining,neg);
        let cursor=b.use_var(cursor_var);
        let (probe_bit,dest_bit)=match kind {
            BitManipKind::Pext => (lowest,cursor),
            BitManipKind::Pdep => (cursor,lowest),
            _=>return Err("bit manipulation kind mismatch".into()),
        };
        let selected=b.ins().band(source,probe_bit);
        let set=b.ins().icmp(IntCC::NotEqual,selected,zero);
        let contribution=b.ins().select(set,dest_bit,zero);
        let out=b.use_var(out_var);
        let next_out=b.ins().bor(out,contribution);
        let next_cursor=b.ins().ishl(cursor,one);
        let decremented=b.ins().isub(remaining,one);
        let next_control=b.ins().band(remaining,decremented);
        b.def_var(out_var,next_out);
        b.def_var(cursor_var,next_cursor);
        b.def_var(control_var,next_control);
        b.ins().jump(header,&[]);
        b.switch_to_block(done);
        Ok(b.use_var(out_var))
    }

    fn lower_va_start(&mut self, b: &mut FunctionBuilder<'_>, list: &CheckedExpr)
        -> Result<Value>
    {
        let state = self.va_start_state
            .ok_or("__builtin_va_start requires a variadic function definition")?;
        let tag = self.expression(b, list)?;
        let gp = b.ins().iconst(types::I32, i64::from(state.gp_offset));
        let fp = b.ins().iconst(types::I32, i64::from(state.fp_offset));
        let flags = ir::MemFlagsData::new();
        b.ins().store(flags, gp, tag, 0);
        b.ins().store(flags, fp, tag, 4);
        b.ins().store(flags, state.overflow_arg_area, tag, 8);
        b.ins().store(flags, state.reg_save_area, tag, 16);
        Ok(b.ins().iconst(types::I32, 0))
    }

    fn lower_va_arg_aggregate(&mut self, b: &mut FunctionBuilder<'_>, list: &CheckedExpr,
        result_ty: &CType) -> Result<Value>
    {
        use sysv_aggregate::{AggregateAbi, EightbyteClass};
        let size_u64 = result_ty.size_bytes(Target::default())
            .ok_or("incomplete SysV va_arg aggregate")?;
        let size = u32::try_from(size_u64)
            .map_err(|_| "SysV va_arg aggregate result too large")?;
        let rounded = stack_aggregate_size(result_ty)?;
        if result_ty.align_bytes(Target::default()).is_some_and(|align| align > 8) {
            return Err("unsupported SysV aggregate-by-value ABI: over-aligned va_arg".into());
        }
        let tag = self.expression(b, list)?;
        let flags = ir::MemFlagsData::new();
        let overflow = b.ins().load(types::I64, flags, tag, 8);
        let slot = b.create_sized_stack_slot(ir::StackSlotData::new(
            ir::StackSlotKind::ExplicitSlot, size, Self::stack_alignment(result_ty)?,
        ));
        let dest = b.ins().stack_addr(types::I64, slot, 0);
        let classes = match aggregate_class(result_ty)? {
            AggregateAbi::Memory => None,
            AggregateAbi::Registers(classes) => Some(classes),
        };
        let Some(classes) = classes else {
            self.copy_bytes(b, dest, overflow, size_u64)?;
            let next = b.ins().iadd_imm_s(overflow, i64::from(rounded));
            b.ins().store(flags, next, tag, 8);
            return Ok(dest);
        };
        let gp_needed = classes.iter()
            .filter(|class| **class == EightbyteClass::Integer).count();
        let sse_needed = classes.iter()
            .filter(|class| **class == EightbyteClass::Sse).count();
        let gp_offset = b.ins().load(types::I32, flags, tag, 0);
        let fp_offset = b.ins().load(types::I32, flags, tag, 4);
        let reg_save = b.ins().load(types::I64, flags, tag, 16);
        let gp_ok = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual,
            gp_offset, (48 - gp_needed * 8) as i64);
        let fp_ok = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual,
            fp_offset, (176 - sse_needed * 16) as i64);
        let available = b.ins().band(gp_ok, fp_ok);
        let reg_block = b.create_block();
        let stack_block = b.create_block();
        let join = b.create_block();
        b.ins().brif(available, reg_block, &[], stack_block, &[]);

        b.switch_to_block(reg_block);
        let mut values = Vec::new();
        let mut gp_index = 0usize;
        let mut sse_index = 0usize;
        for (_start, reg_ty) in aggregate_register_chunks(result_ty)? {
            let sse = reg_ty == types::F32 || reg_ty == types::F64;
            let offset = if sse {
                let offset = b.ins().iadd_imm_s(fp_offset, (sse_index * 16) as i64);
                sse_index += 1;
                offset
            } else {
                let offset = b.ins().iadd_imm_s(gp_offset, (gp_index * 8) as i64);
                gp_index += 1;
                offset
            };
            let byte_offset = b.ins().uextend(types::I64, offset);
            let address = b.ins().iadd(reg_save, byte_offset);
            values.push(b.ins().load(reg_ty, flags, address, 0));
        }
        Self::store_aggregate_registers(b, dest, result_ty, &values)?;
        if gp_needed != 0 {
            let next = b.ins().iadd_imm_s(gp_offset, (gp_needed * 8) as i64);
            b.ins().store(flags, next, tag, 0);
        }
        if sse_needed != 0 {
            let next = b.ins().iadd_imm_s(fp_offset, (sse_needed * 16) as i64);
            b.ins().store(flags, next, tag, 4);
        }
        b.ins().jump(join, &[]);

        b.switch_to_block(stack_block);
        self.copy_bytes(b, dest, overflow, size_u64)?;
        let next = b.ins().iadd_imm_s(overflow, i64::from(rounded));
        b.ins().store(flags, next, tag, 8);
        b.ins().jump(join, &[]);

        b.switch_to_block(join);
        Ok(dest)
    }

    fn lower_va_arg(&mut self, b: &mut FunctionBuilder<'_>, list: &CheckedExpr, result_ty: &CType)
        -> Result<Value>
    {
        if is_aggregate(result_ty) {
            return self.lower_va_arg_aggregate(b, list, result_ty);
        }
        let machine_ty = scalar_type(result_ty)?;
        let is_fp = matches!(machine_ty, types::F32 | types::F64);
        let tag = self.expression(b, list)?;
        let flags = ir::MemFlagsData::new();
        let gp_offset = b.ins().load(types::I32, flags, tag, 0);
        let fp_offset = b.ins().load(types::I32, flags, tag, 4);
        let overflow = b.ins().load(types::I64, flags, tag, 8);
        let reg_save = b.ins().load(types::I64, flags, tag, 16);
        let offset = if is_fp { fp_offset } else { gp_offset };
        let limit = b.ins().iconst(types::I32, if is_fp { 176 } else { 48 });
        let in_registers = b.ins().icmp(IntCC::UnsignedLessThan, offset, limit);
        let reg_block = b.create_block();
        let stack_block = b.create_block();
        let join = b.create_block();
        let result = b.declare_var(machine_ty);
        b.ins().brif(in_registers, reg_block, &[], stack_block, &[]);

        b.switch_to_block(reg_block);
        let byte_offset = b.ins().uextend(types::I64, offset);
        let address = b.ins().iadd(reg_save, byte_offset);
        let value = b.ins().load(machine_ty, flags, address, 0);
        let next_offset = b.ins().iadd_imm_s(offset, if is_fp { 16 } else { 8 });
        b.ins().store(flags, next_offset, tag, if is_fp { 4 } else { 0 });
        b.def_var(result, value);
        b.ins().jump(join, &[]);

        b.switch_to_block(stack_block);
        let value = b.ins().load(machine_ty, flags, overflow, 0);
        let next_overflow = b.ins().iadd_imm_s(overflow, 8);
        b.ins().store(flags, next_overflow, tag, 8);
        b.def_var(result, value);
        b.ins().jump(join, &[]);

        b.switch_to_block(join);
        Ok(b.use_var(result))
    }

    fn lower_va_end(&mut self, b: &mut FunctionBuilder<'_>, list: &CheckedExpr)
        -> Result<Value>
    {
        self.expression(b, list)?;
        Ok(b.ins().iconst(types::I32, 0))
    }

    fn lower_va_copy(&mut self, b: &mut FunctionBuilder<'_>, dest: &CheckedExpr, src: &CheckedExpr)
        -> Result<Value>
    {
        let dest = self.expression(b, dest)?;
        let src = self.expression(b, src)?;
        let flags = ir::MemFlagsData::new();
        for offset in [0i32, 8, 16] {
            let value = b.ins().load(types::I64, flags, src, offset);
            b.ins().store(flags, value, dest, offset);
        }
        Ok(b.ins().iconst(types::I32, 0))
    }

    fn expression(&mut self, b: &mut FunctionBuilder<'_>, expr: &CheckedExpr) -> Result<Value> {
        match &expr.kind {
            CheckedExprKind::Initializer(_) | CheckedExprKind::SparseInitializer(_)
            | CheckedExprKind::DeepInitializer(_) =>
                Err("braced initializer cannot be evaluated as an expression".into()),
            CheckedExprKind::Literal(n) => Ok(b.ins().iconst(scalar_type(&expr.ty)?, *n as i64)),
            CheckedExprKind::FloatLiteral(text) => {
                // Reuse the checked frontend's direct target-rank literal conversion.
                match expr.ty.unqualified() {
                    CType::Floating(FloatRank::Float) => {
                        let bits = mini_c_sema::float_literal::binary32_bits(text)?;
                        Ok(b.ins().f32const(ir::immediates::Ieee32::with_bits(bits)))
                    }
                    CType::Floating(FloatRank::Double) => {
                        let bits = mini_c_sema::float_literal::binary64_bits(text)?;
                        Ok(b.ins().f64const(ir::immediates::Ieee64::with_bits(bits)))
                    }
                    _ => Err("unsupported extended floating-point literal ABI".into()),
                }
            },
            CheckedExprKind::EnumConstant(n) => Ok(b.ins().iconst(scalar_type(&expr.ty)?, *n as i64)),
            CheckedExprKind::StringLiteral(_) | CheckedExprKind::Member(..) |
            CheckedExprKind::BitFieldMember(..) => self.place(b, expr),
            CheckedExprKind::StaticCompoundLiteral { .. } =>
                Err("static compound literal may not be evaluated as an automatic expression".into()),
            CheckedExprKind::CompoundLiteral(_) => {
                let address = self.place(b, expr)?;
                if matches!(expr.ty.unqualified(), CType::Array(..) |
                    CType::Struct { .. } | CType::Union { .. })
                {
                    Ok(address)
                } else {
                    Ok(b.ins().load(scalar_type(&expr.ty)?, memory_flags(&expr.ty), address, 0))
                }
            }
            CheckedExprKind::Name(name) => self.object_address(b, name),
            CheckedExprKind::Load(inner) => {
                check_aggregate_access(&inner.ty)?;
                let address = self.place(b, inner)?;
                if let Some((shift, width, signed, unit_bits)) = Self::bit_field_details(inner) {
                    return Ok(Self::load_bit_field(b, address, shift, width, signed, unit_bits, (memory_flags(&inner.ty), Self::bit_field_window(inner)?)));
                }
                if matches!(&expr.ty, CType::Struct { .. } | CType::Union { .. }) {
                    // Aggregate values are represented by their source address
                    // until the explicit copy in assignment/initialization.
                    Ok(address)
                } else {
                    Ok(b.ins().load(scalar_type(&expr.ty)?, memory_flags(&inner.ty), address, 0))
                }
            }
            CheckedExprKind::ArrayDecay(inner) => self.place(b, inner),
            CheckedExprKind::Convert(inner) => {
                // Casting to void is an evaluated, discarded-value context.
                // Preserve exactly one evaluation (including calls and ++),
                // but do not try to assign a machine scalar type to void.
                if expr.ty.unqualified() == &CType::Void {
                    self.expression(b, inner)?;
                    return Ok(b.ins().iconst(types::I32, 0)); // unused result
                }
                let v = self.expression(b, inner)?;
                Self::convert(b, v, &inner.ty, &expr.ty)
            }
            CheckedExprKind::BuiltinAtomic(_) => Err(
                "GNU atomic builtin requires native TypeId atomic legalization; Cranelift cannot emit an ordinary memory access or external call".into()),
            CheckedExprKind::BuiltinVaStart(list) => self.lower_va_start(b, list),
            CheckedExprKind::BuiltinVaArg { list } =>
                self.lower_va_arg(b, list, &expr.ty),
            CheckedExprKind::BuiltinVaEnd(list) => self.lower_va_end(b, list),
            CheckedExprKind::BuiltinVaCopy { dest, src } =>
                self.lower_va_copy(b, dest, src),
            CheckedExprKind::BuiltinUnreachable => {
                b.ins().trap(ir::TrapCode::unwrap_user(1));
                let dead = b.create_block();
                b.switch_to_block(dead);
                Ok(b.ins().iconst(types::I32, 0))
            }
            CheckedExprKind::BuiltinBitManip(kind,bits,operands) => {
                use mini_c_sema::builtins::BitManipKind as B;
                let ty=match bits {32=>types::I32,64=>types::I64,
                    _=>return Err("unsupported bit manipulation width".into())};
                let expected=if *kind==B::Bextr {3}else{2};
                if operands.len()!=expected {
                    return Err("invalid checked bit manipulation arity".into());
                }
                if matches!(*kind,B::Pext|B::Pdep) {
                    let width_mask=bitmanip_width_mask(*bits);
                    let constant_operand=|operand:&CheckedExpr| -> Option<u64> {
                        if !operand.ty.is_integer() || scalar_type(&operand.ty).ok()?!=ty {
                            return None;
                        }
                        let value=mini_c_sema::const_eval::evaluate(
                            operand,Target::default()).ok()?;
                        Some((value as u64)&width_mask)
                    };
                    let source_constant=constant_operand(&operands[0]);
                    let control_constant=constant_operand(&operands[1]);
                    if let (Some(source),Some(control))=(source_constant,control_constant) {
                        let result=if *kind==B::Pext {
                            pext_scalar(*bits,source,control)
                        } else {
                            pdep_scalar(*bits,source,control)
                        };
                        return Ok(b.ins().iconst(ty,result as i64));
                    }
                    if let Some(control)=control_constant {
                        let source=self.integer_value(b,&operands[0])?;
                        if b.func.dfg.value_type(source)!=ty {
                            return Err("bit manipulation operand width changed after checking".into());
                        }
                        return Self::lower_constant_mask_bitmanip(
                            b,*kind,*bits,source,control);
                    }
                    if source_constant==Some(0) {
                        // The control operand still has to execute once.
                        let control=self.integer_value(b,&operands[1])?;
                        if b.func.dfg.value_type(control)!=ty {
                            return Err("bit manipulation operand width changed after checking".into());
                        }
                        return Ok(b.ins().iconst(ty,0));
                    }
                    let source=self.integer_value(b,&operands[0])?;
                    if b.func.dfg.value_type(source)!=ty {
                        return Err("bit manipulation operand width changed after checking".into());
                    }
                    let control=self.integer_value(b,&operands[1])?;
                    if b.func.dfg.value_type(control)!=ty {
                        return Err("bit manipulation operand width changed after checking".into());
                    }
                    return Self::lower_variable_mask_bitmanip(
                        b,*kind,ty,source,control);
                }
                let mut values=Vec::with_capacity(operands.len());
                for operand in operands {
                    let value=self.integer_value(b,operand)?;
                    if b.func.dfg.value_type(value)!=ty {
                        return Err("bit manipulation operand width changed after checking".into());
                    }
                    values.push(value);
                }
                let zero=b.ins().iconst(ty,0);
                let extract_range=|b:&mut FunctionBuilder<'_>,source,start,width| {
                    let limit=b.ins().iconst(ty,i64::from(*bits));
                    let in_range=b.ins().icmp(IntCC::UnsignedLessThan,start,limit);
                    let shifted=b.ins().ushr(source,start);
                    let remaining=b.ins().isub(limit,start);
                    let shorter=b.ins().icmp(IntCC::UnsignedLessThan,width,remaining);
                    let take=b.ins().select(shorter,width,remaining);
                    let shift=b.ins().isub(limit,take);
                    let all=b.ins().iconst(ty,-1);
                    let candidate_mask=b.ins().ushr(all,shift);
                    let nonzero=b.ins().icmp(IntCC::NotEqual,take,zero);
                    let mask=b.ins().select(nonzero,candidate_mask,zero);
                    let result=b.ins().band(shifted,mask);
                    b.ins().select(in_range,result,zero)
                };
                Ok(match kind {
                    B::Bextr=>extract_range(b,values[0],values[1],values[2]),
                    B::Bzhi=>extract_range(b,values[0],zero,values[1]),
                    B::Pext|B::Pdep=>unreachable!("PEXT/PDEP lowered above"),
                })
            },
            CheckedExprKind::BuiltinIsInfSign(_) =>
                Err("GNU isinf_sign requires native TypeId FP predicate lowering".into()),
            CheckedExprKind::BuiltinIsNan(_) =>
                Err("GNU isnan requires native TypeId FP predicate lowering".into()),
            CheckedExprKind::BuiltinByteSwap(bits,inner) => {
                let value=self.integer_value(b,inner)?;
                let ty=b.func.dfg.value_type(value);
                if ty.bits()!=u32::from(*bits) {return Err("invalid byte-swap width".into());}
                Ok(b.ins().bswap(value))
            }
            CheckedExprKind::BuiltinBitCount(kind,inner) => {
                use mini_c_sema::builtins::BitCountKind::*;
                let value=self.integer_value(b,inner)?;
                let ty=b.func.dfg.value_type(value);
                if !matches!(ty,types::I32|types::I64) {return Err("unsupported bit count width".into());}
                let count=match kind {
                    LeadingZero=>b.ins().clz(value),
                    TrailingZero=>b.ins().ctz(value),
                    Population=>b.ins().popcnt(value),
                };
                Ok(if ty==types::I64 {b.ins().ireduce(types::I32,count)} else {count})
            }
            CheckedExprKind::BuiltinCtz(inner) => {
                // GCC defines __builtin_ctz(0) as undefined behavior. The
                // source must guard zero; CLIF ctz is permitted to produce
                // an arbitrary value for that case. Never promise ctz(0)=32.
                if inner.ty != (CType::Integer { rank: IntRank::Int, unsigned: true }) {
                    return Err("__builtin_ctz requires an unsigned int operand".into());
                }
                let value = self.integer_value(b, inner)?;
                if b.func.dfg.value_type(value) != types::I32 {
                    return Err("__builtin_ctz requires 32-bit int on this backend".into());
                }
                Ok(b.ins().ctz(value))
            }
            CheckedExprKind::Unary(op, inner) => {
                if *op == UnOp::Address {
                    if let (CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }, CheckedExprKind::Name(name)) =
                        (&inner.ty, &inner.kind)
                    {
                        let id = self.functions.get(name)
                            .map(|known| known.id)
                            .ok_or_else(|| format!("missing function declaration for '{name}'"))?;
                        let reference = self.module.declare_func_in_func(id, b.func);
                        return Ok(b.ins().func_addr(types::I64, reference));
                    }
                    return self.place(b, inner);
                }
                if *op == UnOp::Deref {
                    return self.expression(b, inner);
                }
                // All scalar truth conversions (including pointers and NaNs)
                // use the same path as if/while and short-circuit operators.
                if *op == UnOp::Not {
                    let truth = self.condition(b, inner)?;
                    let zero = b.ins().iconst(types::I32, 0);
                    let one = b.ins().iconst(types::I32, 1);
                    return Ok(b.ins().select(truth, zero, one));
                }
                let floating = matches!(inner.ty.unqualified(), CType::Floating(_));
                let val = if floating {
                    self.expression(b, inner)?
                } else {
                    self.integer_value(b, inner)?
                };
                match op {
                    UnOp::Plus => Ok(val),
                    UnOp::Neg => Ok(if floating { b.ins().fneg(val) } else { b.ins().ineg(val) }),
                    UnOp::BitNot if !floating => Ok(b.ins().bnot(val)),
                    UnOp::BitNot => Err("bitwise negation requires integer".into()),
                    UnOp::Address | UnOp::Deref | UnOp::Not => unreachable!(),
                }
            }
            CheckedExprKind::Conditional(condition, yes, no) => {
                // Build separate blocks: evaluating both operands and using a
                // select would incorrectly execute the unchosen side effects.
                let test = self.condition(b, condition)?;
                let then_block = b.create_block();
                let else_block = b.create_block();
                let join = b.create_block();
                let ty = match &expr.ty {
                    CType::Void => types::I32, // no meaningful result value
                    CType::Struct { .. } | CType::Union { .. } => types::I64,
                    other => scalar_type(other)?,
                };
                let result = b.declare_var(ty);
                b.ins().brif(test, then_block, &[], else_block, &[]);

                b.switch_to_block(then_block);
                let left_value = self.expression(b, yes)?;
                b.def_var(result, left_value);
                b.ins().jump(join, &[]);

                b.switch_to_block(else_block);
                let right_value = self.expression(b, no)?;
                b.def_var(result, right_value);
                b.ins().jump(join, &[]);

                b.switch_to_block(join);
                Ok(b.use_var(result))
            }
            CheckedExprKind::StatementExpression { statements, result } => {
                self.scopes.push(HashMap::new());
                let lowered = (|| {
                    for statement in statements {
                        if !self.statement(b, statement)? {
                            return Err("statement expression unexpectedly terminated control flow".into());
                        }
                    }
                    match result {
                        Some(value) => self.expression(b, value),
                        None => Ok(b.ins().iconst(types::I32, 0)),
                    }
                })();
                self.scopes.pop();
                lowered
            }
            CheckedExprKind::Comma(left, right) => {
                // C comma expressions provide a sequence point. Preserve
                // effects from the left before computing the right value.
                self.expression(b, left)?;
                self.expression(b, right)
            }
            CheckedExprKind::Assign(lhs, rhs) => {
                check_aggregate_access(&lhs.ty)?;
                let address = self.place(b, lhs)?;
                let rhs_value = self.expression(b, rhs)?;
                if is_aggregate(&lhs.ty) {
                    let size = lhs.ty.size_bytes(Target::default())
                        .ok_or("incomplete struct assignment")?;
                    self.copy_bytes(b, address, rhs_value, size)?;
                    Ok(address)
                } else if let Some((shift, width, signed, unit_bits)) = Self::bit_field_details(lhs) {
                    Ok(Self::store_bit_field(b, address, rhs_value, (shift, width, signed, unit_bits), (memory_flags(&lhs.ty), Self::bit_field_window(lhs)?), None))
                } else {
                    b.ins().store(memory_flags(&lhs.ty), rhs_value, address, 0);
                    Ok(rhs_value)
                }
            }
            CheckedExprKind::Update { target, increment, postfix, computation_ty } => {
                // ++ and -- must evaluate the lvalue's address exactly once.
                // Postfix yields the loaded old value; prefix the stored new one.
                let address = self.place(b, target)?;
                let details = Self::bit_field_details(target);
                let mut prior = None;
                let old = if let Some((shift, width, signed, unit_bits)) = details {
                    let raw = Self::read_bit_field_unit(b, address, unit_bits, memory_flags(&target.ty), Self::bit_field_window(target)?);
                    prior = Some(raw);
                    Self::extract_bit_field(b, raw, shift, width, signed, unit_bits)
                } else {
                    b.ins().load(scalar_type(&target.ty)?,
                        memory_flags(&target.ty), address, 0)
                };
                let stored = if let CType::Pointer(element) = computation_ty {
                    let width = self.object_size(b, element)?;
                    if *increment { b.ins().iadd(old, width) }
                    else { b.ins().isub(old, width) }
                } else {
                    let promoted = Self::convert(b, old, &target.ty, computation_ty)?;
                    let floating = matches!(computation_ty.unqualified(), CType::Floating(_));
                    let one = match computation_ty.unqualified() {
                        CType::Floating(FloatRank::Float) =>
                            b.ins().f32const(ir::immediates::Ieee32::with_bits(1.0f32.to_bits())),
                        CType::Floating(FloatRank::Double) =>
                            b.ins().f64const(ir::immediates::Ieee64::with_bits(1.0f64.to_bits())),
                        _ => b.ins().iconst(scalar_type(computation_ty)?, 1),
                    };
                    let computed = if floating {
                        if *increment { b.ins().fadd(promoted, one) }
                        else { b.ins().fsub(promoted, one) }
                    } else if *increment {
                        b.ins().iadd(promoted, one)
                    } else {
                        b.ins().isub(promoted, one)
                    };
                    Self::convert(b, computed, computation_ty, &target.ty)?
                };
                let stored = if let Some((shift, width, signed, unit_bits)) = details {
                    Self::store_bit_field(b, address, stored, (shift, width, signed, unit_bits), (memory_flags(&target.ty), Self::bit_field_window(target)?), prior)
                } else {
                    b.ins().store(memory_flags(&target.ty), stored, address, 0);
                    stored
                };
                Ok(if *postfix { old } else { stored })
            }
            CheckedExprKind::CompoundAssign(op, lhs, rhs, computation_ty) => {
                // Never lower as lhs = lhs op rhs: a subscript, dereference,
                // or member expression may compute an address with side effects.
                let address = self.place(b, lhs)?;
                let details = Self::bit_field_details(lhs);
                // Evaluate the RHS before reading the shared storage unit:
                // it may modify a neighboring bit-field in that same unit.
                let bit_rhs = if details.is_some() { Some(self.expression(b, rhs)?) } else { None };
                let mut prior = None;
                let old = if let Some((shift, width, signed, unit_bits)) = details {
                    let raw = Self::read_bit_field_unit(b, address, unit_bits, memory_flags(&lhs.ty), Self::bit_field_window(lhs)?);
                    prior = Some(raw);
                    Self::extract_bit_field(b, raw, shift, width, signed, unit_bits)
                } else {
                    b.ins().load(scalar_type(&lhs.ty)?,
                        memory_flags(&lhs.ty), address, 0)
                };
                if let CType::Pointer(element) = computation_ty {
                    // C pointer +=/-= scales by the complete element size.
                    // The lvalue address above and right expression below
                    // are each computed exactly once.
                    let offset = self.integer_value(b, rhs)?;
                    let displacement = self.pointer_displacement(
                        b, offset, &rhs.ty, element.as_ref())?;
                    let result = match op {
                        BinOp::Add => b.ins().iadd(old, displacement),
                        BinOp::Sub => b.ins().isub(old, displacement),
                        _ => return Err("invalid pointer compound operator".into()),
                    };
                    b.ins().store(memory_flags(&lhs.ty), result, address, 0);
                    return Ok(result);
                }
                let left = Self::convert(b, old, &lhs.ty, computation_ty)?;
                if matches!(computation_ty.unqualified(), CType::Floating(_)) {
                    let right = match bit_rhs { Some(v) => v, None => self.expression(b, rhs)? };
                    let computed = Self::float_binary(b, *op, left, right)?;
                    let stored = Self::convert(b, computed, computation_ty, &lhs.ty)?;
                    return Ok(if let Some((shift, width, signed, unit_bits)) = details {
                        Self::store_bit_field(b, address, stored, (shift, width, signed, unit_bits), (memory_flags(&lhs.ty), Self::bit_field_window(lhs)?), prior)
                    } else {
                        b.ins().store(memory_flags(&lhs.ty), stored, address, 0);
                        stored
                    });
                }
                let mut right = match bit_rhs { Some(v) => v, None => self.integer_value(b, rhs)? };
                if matches!(op, BinOp::Shl | BinOp::Shr) &&
                    b.func.dfg.value_type(right) != b.func.dfg.value_type(left)
                {
                    right = Self::convert(b, right, &rhs.ty, computation_ty)?;
                }
                let unsigned = matches!(computation_ty, CType::Integer { unsigned: true, .. });
                let computed = match op {
                    BinOp::BitAnd => b.ins().band(left, right),
                    BinOp::BitOr => b.ins().bor(left, right),
                    BinOp::BitXor => b.ins().bxor(left, right),
                    BinOp::Add => b.ins().iadd(left, right),
                    BinOp::Sub => b.ins().isub(left, right),
                    BinOp::Mul => b.ins().imul(left, right),
                    BinOp::Div if unsigned => b.ins().udiv(left, right),
                    BinOp::Div => b.ins().sdiv(left, right),
                    BinOp::Mod if unsigned => b.ins().urem(left, right),
                    BinOp::Mod => b.ins().srem(left, right),
                    BinOp::Shl => b.ins().ishl(left, right),
                    BinOp::Shr if unsigned => b.ins().ushr(left, right),
                    BinOp::Shr => b.ins().sshr(left, right),
                    _ => return Err("unsupported compound assignment operator".into()),
                };
                let stored = Self::convert(b, computed, computation_ty, &lhs.ty)?;
                let stored = if let Some((shift, width, signed, unit_bits)) = details {
                    Self::store_bit_field(b, address, stored, (shift, width, signed, unit_bits), (memory_flags(&lhs.ty), Self::bit_field_window(lhs)?), prior)
                } else {
                    b.ins().store(memory_flags(&lhs.ty), stored, address, 0);
                    stored
                };
                // Assignment expressions yield the value actually stored,
                // including narrowing back to char or another small type.
                Ok(stored)
            }
            CheckedExprKind::Binary(op, lhs, rhs) => {
                if matches!(op, BinOp::And | BinOp::Or) {
                    return self.short_circuit(b, *op, lhs, rhs);
                }
                if matches!(lhs.ty.unqualified(), CType::Floating(_)) {
                    let left = self.expression(b, lhs)?;
                    let right = self.expression(b, rhs)?;
                    return Self::float_binary(b, *op, left, right);
                }
                if matches!(op, BinOp::Add | BinOp::Sub)
                    && matches!(&expr.ty, CType::Pointer(_))
                {
                    return self.pointer_offset(b, *op, lhs, rhs);
                }
                if *op == BinOp::Sub {
                    if let (CType::Pointer(element), CType::Pointer(_)) = (&lhs.ty, &rhs.ty) {
                        // The checker establishes compatible complete object
                        // pointees. Cranelift addresses are byte offsets;
                        // pointer difference is a signed element count.
                        let left = self.expression(b, lhs)?;
                        let right = self.expression(b, rhs)?;
                        let bytes = b.ins().isub(left, right);
                        return Ok(if element.size_bytes(Target::default()) == Some(1) {
                            bytes
                        } else {
                            let scale = self.object_size(b, element)?;
                            b.ins().sdiv(bytes, scale)
                        });
                    }
                }
                // Checked pointer comparisons are represented using integer-valued
                // Cranelift addresses. The type checker has already validated the
                // operands and converted null pointer constants to pointer type.
                let pointer_comparison = matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
                    && (matches!(&lhs.ty, CType::Pointer(_)) || matches!(&rhs.ty, CType::Pointer(_)));
                let mut left = if pointer_comparison { self.expression(b, lhs)? } else { self.integer_value(b, lhs)? };
                let mut right = if pointer_comparison { self.expression(b, rhs)? } else { self.integer_value(b, rhs)? };
                if pointer_comparison {
                    // Null pointer constants may retain integer type in the checked IR.
                    // Compare pointer-sized addresses, never mismatched I32/I64 values.
                    if b.func.dfg.value_type(left) != types::I64 { left = Self::convert(b, left, &lhs.ty, &CType::Pointer(Box::new(CType::Void)))?; }
                    if b.func.dfg.value_type(right) != types::I64 { right = Self::convert(b, right, &rhs.ty, &CType::Pointer(Box::new(CType::Void)))?; }
                }
                let unsigned = pointer_comparison || matches!(&lhs.ty, CType::Integer { unsigned: true, .. });
                if matches!(op, BinOp::Shl | BinOp::Shr) {
                    // Cranelift's shift instructions operate at the width of
                    // the promoted left operand, independent of the promoted
                    // right operand's C type.
                    if b.func.dfg.value_type(right) != b.func.dfg.value_type(left) {
                        right = Self::convert(b, right, &rhs.ty, &lhs.ty)?;
                    }
                }
                let value = match op {
                    BinOp::Add => b.ins().iadd(left, right),
                    BinOp::Sub => b.ins().isub(left, right),
                    BinOp::Mul => b.ins().imul(left, right),
                    BinOp::BitAnd => b.ins().band(left, right),
                    BinOp::BitOr => b.ins().bor(left, right),
                    BinOp::BitXor => b.ins().bxor(left, right),
                    BinOp::Shl => b.ins().ishl(left, right),
                    BinOp::Shr if unsigned => b.ins().ushr(left, right),
                    BinOp::Shr => b.ins().sshr(left, right),
                    BinOp::Div => if unsigned { b.ins().udiv(left, right) } else { b.ins().sdiv(left, right) },
                    BinOp::Mod => if unsigned { b.ins().urem(left, right) } else { b.ins().srem(left, right) },
                    BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                        let cc = match op {
                            BinOp::Eq => IntCC::Equal,
                            BinOp::Ne => IntCC::NotEqual,
                            BinOp::Lt if unsigned => IntCC::UnsignedLessThan,
                            BinOp::Lt => IntCC::SignedLessThan,
                            BinOp::Le if unsigned => IntCC::UnsignedLessThanOrEqual,
                            BinOp::Le => IntCC::SignedLessThanOrEqual,
                            BinOp::Gt if unsigned => IntCC::UnsignedGreaterThan,
                            BinOp::Gt => IntCC::SignedGreaterThan,
                            BinOp::Ge if unsigned => IntCC::UnsignedGreaterThanOrEqual,
                            BinOp::Ge => IntCC::SignedGreaterThanOrEqual,
                            _ => unreachable!(),
                        };
                        let flag = b.ins().icmp(cc, left, right);
                        return Ok(Self::boolean(b, flag));
                    }
                    BinOp::And | BinOp::Or => unreachable!(),
                };
                Ok(value)
            }
            CheckedExprKind::Call(callee, args) => {
                // Cranelift 0.136 has fixed-arity SystemV signatures but no
                // variadic AL operand. The per-callsite tail thunk sets AL to
                // the count of used vector argument registers, preserving
                // GP, SSE and outgoing stack arguments before jumping to libc.
                let variadic = match &callee.ty {
                    CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. } => true,
                    CType::Pointer(inner) =>
                        matches!(inner.as_ref(), CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }),
                    _ => false,
                };
                let function_ty = match callee.ty.unqualified() {
                    CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. } => callee.ty.unqualified(),
                    CType::Pointer(inner) if matches!(inner.unqualified(),
                        CType::Function { .. } | CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) => inner.unqualified(),
                    _ => return Err("call target is not a function".into()),
                };
                let result_ty = match function_ty {
                    CType::Function { result, .. } | CType::VariadicFunction { result, .. } | CType::UnprototypedFunction { result } =>
                        result.as_ref(),
                    _ => unreachable!(),
                };
                let call_sig = if variadic {
                    let params: Vec<_> = args.iter().map(|arg| arg.ty.clone()).collect();
                    Some(signature_for_params(self.module, &params, result_ty)?)
                } else {
                    Some(signature(self.module, function_ty)?)
                };
                // Hidden MEMORY-class return address must be the first ABI
                // argument (RDI). Allocate before evaluating source args.
                let sret_address = if returns_in_memory(result_ty)? {
                    let size = u32::try_from(result_ty.size_bytes(Target::default())
                        .ok_or("incomplete SysV MEMORY return aggregate")?)
                        .map_err(|_| "oversized SysV MEMORY call result")?;
                    let slot = b.create_sized_stack_slot(ir::StackSlotData::new(
                        ir::StackSlotKind::ExplicitSlot, size, Self::stack_alignment(result_ty)?,
                    ));
                    Some(b.ins().stack_addr(types::I64, slot, 0))
                } else { None };
                let mut values = Vec::with_capacity(args.len() + usize::from(sret_address.is_some()));
                if let Some(address) = sret_address { values.push(address); }
                let mut abi_index = values.len();
                for arg in args {
                    let value = self.expression(b, arg)?;
                    if is_aggregate(&arg.ty) {
                        if matches!(call_sig.as_ref().and_then(|sig| sig.params.get(abi_index))
                            .map(|p| p.purpose),
                            Some(ir::ArgumentPurpose::StructArgument(_)))
                        {
                            // StructArgument's CLIF value is a source address;
                            // Cranelift copies the bytes to the outgoing stack.
                            let source = self.outgoing_stack_aggregate(b, value, &arg.ty)?;
                            values.push(source);
                            abi_index += 1;
                        } else {
                            let packed = Self::load_aggregate_registers(b, value, &arg.ty)?;
                            abi_index += packed.len();
                            values.extend(packed);
                        }
                    } else {
                        values.push(value);
                        abi_index += 1;
                    }
                }
                if let Some(sig) = &call_sig {
                    if abi_index != sig.params.len() {
                        return Err("internal SysV aggregate argument count mismatch".into());
                    }
                }
                let inst = if variadic {
                    let mut sig = call_sig.ok_or("missing variadic call signature")?;
                    let mut sse_count = 0u8;
                    let mut gp_count = 0u8;
                    let mut stack_slots = 0i32;
                    for param in &sig.params {
                        if let ir::ArgumentPurpose::StructArgument(size) = param.purpose {
                            let slots = i32::try_from(size / 8).map_err(|_| "too many SysV stack arguments")?;
                            stack_slots = stack_slots.checked_add(slots).ok_or("too many SysV stack arguments")?;
                            continue;
                        }
                        let ty = param.value_type;
                        if ty == types::F32 || ty == types::F64 {
                            if sse_count == 8 { stack_slots += 1; }
                            else { sse_count += 1; }
                        } else if gp_count == 6 { stack_slots += 1; }
                        else { gp_count += 1; }
                    }
                    let target = if let (CheckedExprKind::Name(name),
                        CType::VariadicFunction { .. } | CType::UnprototypedFunction { .. }) = (&callee.kind, &callee.ty)
                    {
                        SysvThunkTarget::Direct(self.functions.get(name)
                            .map(|known| known.id)
                            .ok_or_else(|| format!("missing variadic function declaration for '{name}'"))?)
                    } else {
                        // Append the target pointer after every actual C argument.
                        // It occupies the next free GP register or a new stack
                        // slot, never shifting the real arguments. Tail-jumping
                        // leaves the caller responsible for all stack cleanup.
                        let address = self.expression(b, callee)?;
                        sig.params.push(AbiParam::new(types::I64));
                        values.push(address);
                        if gp_count < 6 { SysvThunkTarget::IndirectRegister(gp_count) }
                        else {
                            SysvThunkTarget::IndirectStack(stack_slots.checked_mul(8)
                                .and_then(|n| n.checked_add(8)).ok_or("too many SysV stack arguments")?)
                        }
                    };
                    let key = SysvVarargThunkKey { signature: sig, target, sse_count };
                    let wrapper = if let Some(wrapper) = self.vararg_thunks.by_key.get(&key).copied() {
                        wrapper
                    } else {
                        let wrapper_name = format!(
                            "__mini_c_sysv_gpvar_{}", self.vararg_thunks.entries.len());
                        let wrapper = self.module.declare_function(
                            &wrapper_name, ClLinkage::Import, &key.signature
                        ).map_err(|e| format!("declaring SysV variadic thunk: {e}"))?;
                        self.vararg_thunks.by_key.insert(key, wrapper);
                        self.vararg_thunks.entries.push(SysvVarargThunk {
                            wrapper, target, sse_count,
                        });
                        wrapper
                    };
                    let reference = if let Some(reference) = self.vararg_refs.get(&wrapper).copied() {
                        reference
                    } else {
                        let reference = self.module.declare_func_in_func(wrapper, b.func);
                        self.vararg_refs.insert(wrapper, reference);
                        reference
                    };
                    b.ins().call(reference, &values)
                } else if let (CheckedExprKind::Name(name), CType::Function { .. }) =
                    (&callee.kind, &callee.ty)
                {
                    let id = if let Some(spec) = mini_c_sema::runtime_builtin_callee(name) {
                        let sig = call_sig.as_ref().ok_or("missing runtime builtin signature")?;
                        self.module.declare_function(spec.library_symbol, ClLinkage::Import, sig)
                            .map_err(|e| format!("declaring runtime builtin: {e}"))?
                    } else {
                        self.functions.get(name)
                            .map(|known| known.id)
                            .ok_or_else(|| format!("missing function declaration for '{name}'"))?
                    };
                    let refid = self.module.declare_func_in_func(id, b.func);
                    b.ins().call(refid, &values)
                } else {
                    let function_ty = match &callee.ty {
                        CType::Function { .. } => &callee.ty,
                        CType::Pointer(inner) if matches!(inner.as_ref(), CType::Function { .. }) =>
                            inner.as_ref(),
                        _ => return Err("indirect call requires a checked function pointer".into()),
                    };
                    let sig = signature(self.module, function_ty)?;
                    let sigref = b.func.import_signature(sig);
                    let address = self.expression(b, callee)?;
                    b.ins().call_indirect(sigref, address, &values)
                };
                let results = b.inst_results(inst).to_vec();
                if let Some(address) = sret_address {
                    // A MEMORY-class call writes directly into the allocated
                    // C result object. RAX also contains the same pointer.
                    Ok(address)
                } else if is_aggregate(result_ty) {
                    let size = u32::try_from(result_ty.size_bytes(Target::default())
                        .ok_or("incomplete aggregate call result")?)
                        .map_err(|_| "aggregate call result too large")?;
                    let slot = b.create_sized_stack_slot(ir::StackSlotData::new(
                        ir::StackSlotKind::ExplicitSlot, size, Self::stack_alignment(result_ty)?,
                    ));
                    let address = b.ins().stack_addr(types::I64, slot, 0);
                    Self::store_aggregate_registers(b, address, result_ty, &results)?;
                    Ok(address)
                } else if let Some(&result) = results.first() {
                    Ok(result)
                } else {
                    // All valid uses of a void function are statement expressions.
                    Ok(b.ins().iconst(types::I32, 0))
                }
            }
        }
    }


    /// Each case/default is its own source-level entry point. Discover labels
    /// recursively across ordinary blocks and control statements, but never
    /// descend into a nested switch: that switch owns an independent case
    /// namespace (and will build its own dispatch map on lowering).
    fn collect_switch_cases<'a>(
        stmt: &'a CheckedStmt,
        labels: &mut Vec<(&'a CheckedStmt, Option<(i128,i128)>)>,
    ) {
        match stmt {
            CheckedStmt::Case { value, high, body } => {
                labels.push((stmt, Some((*value,*high))));
                Self::collect_switch_cases(body, labels);
            }
            CheckedStmt::Default(body) => {
                labels.push((stmt, None));
                Self::collect_switch_cases(body, labels);
            }
            CheckedStmt::Block(stmts) => {
                for stmt in stmts { Self::collect_switch_cases(stmt, labels); }
            }
            CheckedStmt::Label { body, .. } => Self::collect_switch_cases(body, labels),
            CheckedStmt::If { then, otherwise, .. } => {
                Self::collect_switch_cases(then, labels);
                if let Some(otherwise) = otherwise {
                    Self::collect_switch_cases(otherwise, labels);
                }
            }
            CheckedStmt::While { body, .. } | CheckedStmt::DoWhile { body, .. } =>
                Self::collect_switch_cases(body, labels),
            CheckedStmt::For(for_loop) => {
                if let Some(init) = &for_loop.init {
                    Self::collect_switch_cases(init, labels);
                }
                Self::collect_switch_cases(&for_loop.body, labels);
            }
            CheckedStmt::Switch { .. } => {} // inner switch owns its cases
            _ => {}
        }
    }

    /// Source labels are CFG entry blocks. Evaluate the controlling expression
    /// exactly once, then dispatch to the matching node (or default/exit).
    /// Ordinary switch-body entry is intentionally disconnected: C dispatch
    /// cannot execute statements preceding the first matching case.
    ///
    /// Local stack slots are bound independently of the runtime declaration
    /// path, so jumping over an initializer cannot inherit an invalid SSA
    /// stack_addr nor execute the skipped initializer.
    fn switch_statement(
        &mut self, b: &mut FunctionBuilder<'_>,
        control: &CheckedExpr, body: &CheckedStmt,
    ) -> Result<bool> {
        let control_value = self.expression(b, control)?;
        let control_type = scalar_type(&control.ty)?;
        let mut source_labels = Vec::new();
        Self::collect_switch_cases(body, &mut source_labels);
        if source_labels.is_empty() && !self.contains_referenced_label(body) {
            // The switch dispatch cannot enter a body without cases. A
            // function-scoped goto label inside it is a separate legal entry
            // and is handled below even if no case/default exists.
            return Ok(true);
        }

        let mut label_blocks = HashMap::new();
        let mut cases = Vec::new();
        let mut default = None;
        for (source, value) in source_labels {
            let block = b.create_block();
            label_blocks.insert(checked_stmt_id(source), block);
            if let Some(value) = value {
                cases.push((value, block));
            } else {
                default = Some(block);
            }
        }

        let exit = b.create_block();
        for ((value,high), arm) in cases {
            let next = b.create_block();
            // Checked case values were normalized to the promoted controlling
            // type. Preserve the same low-bit conversion for both signed and
            // unsigned long / int as the previous direct-arm emitter.
            let immediate = if control_type == types::I64 {
                value as i64
            } else {
                value as i32 as i64
            };
            let matches=if value==high {
                b.ins().icmp_imm_s(IntCC::Equal,control_value,immediate)
            } else {
                // Modular subtraction maps the inclusive source interval to
                // [0, high-low], including signed ranges crossing zero.
                let offset=b.ins().iadd_imm_s(control_value,immediate.wrapping_neg());
                let span=if control_type==types::I64 {
                    (high-value) as i64
                } else {(high-value) as i32 as i64};
                b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual,offset,span)
            };
            b.ins().brif(matches, arm, &[], next, &[]);
            b.switch_to_block(next);
        }
        b.ins().jump(default.unwrap_or(exit), &[]);

        self.breaks.push((exit, false));
        self.switch_labels.push(label_blocks);
        // The body is emitted for its nested case entry blocks, not as a
        // fallthrough successor of the switch dispatch or any outer block.
        let disconnected_entry = b.create_block();
        b.switch_to_block(disconnected_entry);
        let live = self.statement(b, body)?;
        if live { b.ins().jump(exit, &[]); }
        self.switch_labels.pop();
        let (_, break_reaches_exit) = self.breaks.pop().expect("active switch break scope");
        b.switch_to_block(exit);
        if default.is_some() && !live && !break_reaches_exit {
            // All dispatch paths end in returns/traps, with no path to the
            // synthetic exit. Retain the existing conservative fallthrough
            // contract for a non-void function with no trailing return.
            b.ins().trap(ir::TrapCode::unwrap_user(1));
            Ok(false)
        } else {
            Ok(true)
        }
    }

    fn entry_facts(&self, stmt: &CheckedStmt) -> EntryFacts {
        self.entry_facts.get(&checked_stmt_id(stmt)).copied().unwrap_or_default()
    }

    /// Is a case/default targeted by the innermost active switch dispatch in
    /// this statement subtree? Ignore case labels owned by a nested switch.
    fn contains_active_switch_case(&self, stmt: &CheckedStmt) -> bool {
        self.switch_labels.last().is_some_and(|mapping| !mapping.is_empty())
            && self.entry_facts(stmt).active_switch_case
    }

    /// Does this subtree have an ordinary C label targeted by a goto?
    /// A goto can enter a switch without evaluating its control expression;
    /// case/default dispatch remains independent and scoped per switch.
    fn contains_referenced_label(&self, stmt: &CheckedStmt) -> bool {
        self.entry_facts(stmt).referenced_label
    }

    /// Lower a lexical block even if it has no natural incoming fallthrough:
    /// a goto may enter a label inside nested compounds or control constructs.
    /// Dead declarations still register storage, but never execute initializers
    /// or default stores. Unreachable control entries are kept disconnected
    /// from normal execution while their nested label blocks remain reachable.
    fn lower_block(
        &mut self, b: &mut FunctionBuilder<'_>,
        stmts: &[CheckedStmt], mut live: bool,
    ) -> Result<bool> {
        self.scopes.push(HashMap::new());
        for stmt in stmts {
            let mut tail = stmt;
            let mut chain = Vec::new();
            while let CheckedStmt::Label { name, body } = tail {
                chain.push(name.as_str());
                tail = body;
            }
            let referenced = chain.iter()
                .any(|name| self.referenced_labels.contains(*name));
            if !live && !referenced {
                match tail {
                    CheckedStmt::Decl(CheckedDecl { name, ty, storage, runtime_bounds, linkage, .. }) => {
                        if !matches!(*storage, StorageClass::Default | StorageClass::Register | StorageClass::Static | StorageClass::Extern) {
                            return Err(format!("M2.5 does not emit storage-class local '{name}'"));
                        }
                        for (id, bound) in runtime_bounds {
                            self.bind_storage(b, &mini_c_sema::vla_bound_name(*id), &bound.ty)?;
                        }
                        if *storage == StorageClass::Extern {
                            self.bind_external(name, ty, *linkage, storage.is_thread_local())?;
                        } else if *storage != StorageClass::Static {
                            self.bind_storage(b, name, ty)?;
                        }
                    }
                    CheckedStmt::Typedef { runtime_bounds, .. } => {
                        for (id, bound) in runtime_bounds {
                            self.bind_storage(b, &mini_c_sema::vla_bound_name(*id), &bound.ty)?;
                        }
                    }
                    CheckedStmt::Block(inner) if self.contains_referenced_label(tail)
                        || self.contains_active_switch_case(tail) =>
                    {
                        live = self.lower_block(b, inner, false)?;
                    }
                    CheckedStmt::If { .. } | CheckedStmt::While { .. }
                    | CheckedStmt::DoWhile { .. } | CheckedStmt::For(_)
                    | CheckedStmt::Switch { .. }
                        if self.contains_referenced_label(tail)
                            || self.contains_active_switch_case(tail) =>
                    {
                        // The lexical entry is bypassed. Build its normal
                        // condition/init/switch-dispatch paths on a
                        // disconnected block while the nested goto or case
                        // entry receives its own real CFG edge.
                        let dead_entry = b.create_block();
                        b.switch_to_block(dead_entry);
                        live = self.statement(b, tail)?;
                    }
                    CheckedStmt::Case { .. } | CheckedStmt::Default(_)
                        if self.contains_active_switch_case(tail)
                            || self.contains_referenced_label(tail) =>
                    {
                        let dead_entry = b.create_block();
                        b.switch_to_block(dead_entry);
                        live = self.statement(b, tail)?;
                    }
                    _ => {}
                }
                continue;
            }
            // Each consecutive label owns a distinct CFG block; fallthrough
            // to it is explicit, and a goto can directly target any label.
            for name in chain {
                let target = *self.labels.get(name)
                    .ok_or_else(|| format!("unplanned native label '{name}'"))?;
                if live {
                    b.ins().jump(target, &[]);
                }
                b.switch_to_block(target);
                live = true;
            }
            live = self.statement(b, tail)?;
        }
        self.scopes.pop();
        Ok(live)
    }

    fn lower_local_decl(&mut self, b: &mut FunctionBuilder<'_>, decl: &CheckedDecl) -> Result<()> {
        let CheckedDecl { name, ty, storage, initializer, runtime_bounds, linkage, .. } = decl;
        if !matches!(*storage, StorageClass::Default | StorageClass::Register | StorageClass::Static | StorageClass::Extern) {
            return Err(format!("M2.5 does not emit storage-class local '{name}'"));
        }
        if ty.is_variable_array() {
            return Err("automatic VLA storage requires dynamic stack allocation".into());
        }
        for (id, bound) in runtime_bounds {
            let value = self.expression(b, bound)?;
            self.bind(b, &mini_c_sema::vla_bound_name(*id), &bound.ty, Some(value))?;
        }
        // Static storage was initialized in the object file, not
        // at the declaration's runtime control-flow position.
        if *storage == StorageClass::Static { return Ok(()); }
        if *storage == StorageClass::Extern {
            self.bind_external(name, ty, *linkage, storage.is_thread_local())?;
            return Ok(());
        }
        if let Some(initializer) = initializer {
            self.bind_storage(b, name, ty)?;
            let address = self.object_address(b, name)?;
            self.initialize_object(b, address, ty, initializer)?;
        } else {
            self.bind(b, name, ty, None)?;
        }
        Ok(())
    }

    /// Returns whether control can fall through to the next statement.
    fn statement(&mut self, b: &mut FunctionBuilder<'_>, stmt: &CheckedStmt) -> Result<bool> {
        match stmt {
            CheckedStmt::Block(stmts) => self.lower_block(b, stmts, true),
            CheckedStmt::Typedef { runtime_bounds, .. } => {
                for (id, bound) in runtime_bounds {
                    let value = self.expression(b, bound)?;
                    self.bind(b, &mini_c_sema::vla_bound_name(*id), &bound.ty, Some(value))?;
                }
                Ok(true)
            }
            CheckedStmt::Tag => Ok(true),
            CheckedStmt::Goto { target } => {
                let block = *self.labels.get(target)
                    .ok_or_else(|| format!("unplanned native goto target '{target}'"))?;
                b.ins().jump(block, &[]);
                Ok(false)
            }
            CheckedStmt::Label { name, body } => {
                // Direct label child of if/while/do/for. Compound-statement
                // label chains are handled by lower_block, which can resume
                // after a preceding terminator.
                let target = *self.labels.get(name)
                    .ok_or_else(|| format!("unplanned native label '{name}'"))?;
                b.ins().jump(target, &[]);
                b.switch_to_block(target);
                self.statement(b, body)
            },
            CheckedStmt::Decl(decl) => {
                self.lower_local_decl(b, decl)?;
                Ok(true)
            }
            CheckedStmt::DeclGroup(stmts) => {
                for stmt in stmts {
                    if !self.statement(b, stmt)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            CheckedStmt::BasicAsm { .. } | CheckedStmt::ExtendedAsm { .. } => Err(
                "GNU basic asm is preserved by the parser but unsupported by the Cranelift backend; use the native ASM2 path once implemented".into()
            ),
            CheckedStmt::Expr(expr) => {
                if let Some(expr) = expr {
                    if matches!(expr.kind, CheckedExprKind::BuiltinUnreachable) {
                        b.ins().trap(ir::TrapCode::unwrap_user(1));
                        return Ok(false);
                    }
                    self.expression(b, expr)?;
                }
                Ok(true)
            }
            CheckedStmt::MustTailReturn(_) => Err(
                "musttail requires a backend with guaranteed physical tail transfer; the Cranelift reference emitter does not prove this ABI contract".into()
            ),
            CheckedStmt::Return(value) => {
                if let Some(expr) = value {
                    let v = self.expression(b, expr)?;
                    if let Some(destination) = self.sret_address {
                        let size = self.result_ty.size_bytes(Target::default())
                            .ok_or("incomplete SysV MEMORY return aggregate")?;
                        self.copy_bytes(b, destination, v, size)?;
                        b.ins().return_(&[]);
                    } else if is_aggregate(&self.result_ty) {
                        let values = Self::load_aggregate_registers(b, v, &self.result_ty)?;
                        b.ins().return_(&values);
                    } else {
                        b.ins().return_(&[v]);
                    }
                } else {
                    b.ins().return_(&[]);
                }
                Ok(false)
            }
            CheckedStmt::If { cond, then, otherwise } => {
                let cond = self.condition(b, cond)?;
                let then_block = b.create_block();
                let join = b.create_block();
                let else_block = if otherwise.is_some() { b.create_block() } else { join };
                b.ins().brif(cond, then_block, &[], else_block, &[]);
                b.switch_to_block(then_block);
                let then_live = self.statement(b, then)?;
                if then_live { b.ins().jump(join, &[]); }
                let else_live = if let Some(otherwise) = otherwise {
                    b.switch_to_block(else_block);
                    let live = self.statement(b, otherwise)?;
                    if live { b.ins().jump(join, &[]); }
                    live
                } else { true };
                if then_live || else_live {
                    b.switch_to_block(join);
                    Ok(true)
                } else {
                    // Every predecessor has returned. Seal an intentionally
                    // unreachable join so Cranelift still sees a terminator.
                    b.switch_to_block(join);
                    b.ins().trap(ir::TrapCode::unwrap_user(1));
                    Ok(false)
                }
            }
            CheckedStmt::While { cond, body } => {
                let header = b.create_block();
                let loop_body = b.create_block();
                let exit = b.create_block();
                b.ins().jump(header, &[]);
                b.switch_to_block(header);
                let cond = self.condition(b, cond)?;
                b.ins().brif(cond, loop_body, &[], exit, &[]);
                self.loops.push((exit, header));
                self.breaks.push((exit, false));
                b.switch_to_block(loop_body);
                let body_live = self.statement(b, body)?;
                self.breaks.pop();
                self.loops.pop();
                if body_live { b.ins().jump(header, &[]); }
                b.switch_to_block(exit);
                Ok(true)
            }
            CheckedStmt::DoWhile { body, cond } => {
                let loop_body = b.create_block();
                let test = b.create_block();
                let exit = b.create_block();
                // Unlike while, do-while always executes the body first.
                b.ins().jump(loop_body, &[]);
                self.loops.push((exit, test));
                self.breaks.push((exit, false));
                b.switch_to_block(loop_body);
                let body_live = self.statement(b, body)?;
                self.breaks.pop();
                self.loops.pop();
                if body_live { b.ins().jump(test, &[]); }
                // A continue in a do-while must evaluate its condition,
                // not restart the body directly.
                b.switch_to_block(test);
                let value = self.condition(b, cond)?;
                b.ins().brif(value, loop_body, &[], exit, &[]);
                b.switch_to_block(exit);
                Ok(true)
            }
            CheckedStmt::For(for_loop) => {
                let (init, cond, step, body) = (
                    &for_loop.init, &for_loop.cond, &for_loop.step, &for_loop.body,
                );
                self.scopes.push(HashMap::new());
                if let Some(init) = init {
                    if !self.statement(b, init)? {
                        return Err("invalid terminating for-loop initializer".into());
                    }
                }
                let header = b.create_block();
                let loop_body = b.create_block();
                // Unlike while, continue must evaluate the for increment.
                let increment = b.create_block();
                let exit = b.create_block();
                b.ins().jump(header, &[]);
                b.switch_to_block(header);
                if let Some(cond) = cond {
                    let value = self.condition(b, cond)?;
                    b.ins().brif(value, loop_body, &[], exit, &[]);
                } else {
                    b.ins().jump(loop_body, &[]);
                }
                self.loops.push((exit, increment));
                self.breaks.push((exit, false));
                b.switch_to_block(loop_body);
                let body_live = self.statement(b, body)?;
                self.breaks.pop();
                self.loops.pop();
                if body_live { b.ins().jump(increment, &[]); }
                b.switch_to_block(increment);
                if let Some(step) = step {
                    self.expression(b, step)?;
                }
                b.ins().jump(header, &[]);
                b.switch_to_block(exit);
                self.scopes.pop();
                Ok(true)
            }
            CheckedStmt::Switch { control, body } => self.switch_statement(b, control, body),
            CheckedStmt::Case { body, .. } | CheckedStmt::Default(body) => {
                let target = self.switch_labels.last()
                    .and_then(|scope| scope.get(&checked_stmt_id(stmt)))
                    .copied()
                    .ok_or("native case/default label has no switch dispatch block")?;
                b.ins().jump(target, &[]);
                b.switch_to_block(target);
                self.statement(b, body)
            },
            CheckedStmt::Break => {
                let (break_dest, reaches_exit) = self.breaks.last_mut()
                    .ok_or("break outside loop or switch in checked IR")?;
                *reaches_exit = true;
                b.ins().jump(*break_dest, &[]);
                Ok(false)
            }
            CheckedStmt::Continue => {
                let (_, continue_dest) = self.loops.last()
                    .copied().ok_or("continue outside loop in checked IR")?;
                b.ins().jump(continue_dest, &[]);
                Ok(false)
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn clif_for_first_function(source: &str) -> String {
        let mut parser = Parser::new(source);
        let mut checker = Checker::new(Target::default()).expect("checker");
        let function = loop {
            let item = parser.next_item().expect("parse").expect("function item");
            if let CheckedItem::Function(function) = checker.check_item(item).expect("check") {
                break function;
            }
        };
        checker.finish_translation_unit().expect("finish check");
        let mut compiler = Compiler::new().expect("compiler");
        let (_, ctx) = compiler.compile_function(function).expect("lower function");
        ctx.func.to_string()
    }

    fn reset_cfg_rebuilds() {
        super::CFG_REBUILDS.with(|count| count.set(0));
    }

    fn cfg_rebuilds() -> usize {
        super::CFG_REBUILDS.with(std::cell::Cell::get)
    }

    fn reset_entry_fact_visits() {
        super::ENTRY_FACT_VISITS.with(|count| count.set(0));
    }

    fn entry_fact_visits() -> usize {
        super::ENTRY_FACT_VISITS.with(std::cell::Cell::get)
    }

    fn clif_opcode_count(clif: &str, opcode: &str) -> usize {
        clif.lines().filter(|line| {
            let line = line.split(';').next().unwrap_or("").trim();
            let text = line.split_once('=').map_or(line, |(_, rhs)| rhs.trim());
            let operation = text.split_whitespace().next().unwrap_or("");
            operation == opcode
                || operation.strip_prefix(opcode)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        }).count()
    }

    #[test]
    fn pext_pdep_dynamic_lowering_is_bounded_and_constant_paths_fold() {
        fn instruction_count(clif: &str) -> usize {
            clif.lines().filter(|line| {
                let line = line.split(';').next().unwrap_or("").trim();
                !line.is_empty() && !line.ends_with(':') && line != "{" && line != "}"
                    && !line.starts_with("function ")
            }).count()
        }
        for (name, source) in [
            ("pext64_dynamic", "unsigned long f(unsigned long x, unsigned long m) { return __builtin_pext64(x, m); }"),
            ("pdep64_dynamic", "unsigned long f(unsigned long x, unsigned long m) { return __builtin_pdep64(x, m); }"),
            ("pext32_dynamic", "unsigned f(unsigned x, unsigned m) { return __builtin_pext32(x, m); }"),
            ("pdep32_dynamic", "unsigned f(unsigned x, unsigned m) { return __builtin_pdep32(x, m); }"),
        ] {
            let clif = clif_for_first_function(source);
            let total = instruction_count(&clif);
            assert!(total <= 64, "{name} emitted {total} instructions:\n{clif}");
            assert!(clif_opcode_count(&clif, "select") <= 2,
                "{name} unrolled select expansion:\n{clif}");
            assert!(clif_opcode_count(&clif, "icmp") <= 4,
                "{name} unrolled mask walks:\n{clif}");
            assert!(clif_opcode_count(&clif, "brif") >= 1
                && clif_opcode_count(&clif, "jump") >= 2,
                "{name} should lower to a bounded CFG loop:\n{clif}");
        }
        for (name, source) in [
            ("pext64_const_args", "unsigned long f(void) { return __builtin_pext64(0x123456789abcdef0UL, 0xf0f00ff033cc55aaUL); }"),
            ("pdep64_const_args", "unsigned long f(void) { return __builtin_pdep64(0x123456789abcdef0UL, 0xf0f00ff033cc55aaUL); }"),
            ("pext32_const_args", "unsigned f(void) { return __builtin_pext32(0x89abcdefU, 0xf0f033ccU); }"),
            ("pdep32_const_args", "unsigned f(void) { return __builtin_pdep32(0x89abcdefU, 0xf0f033ccU); }"),
        ] {
            let clif = clif_for_first_function(source);
            let total = instruction_count(&clif);
            assert!(total <= 4, "{name} did not constant fold ({total}):\n{clif}");
            assert_eq!(clif_opcode_count(&clif, "select"), 0, "{clif}");
            assert_eq!(clif_opcode_count(&clif, "brif"), 0, "{clif}");
            assert_eq!(clif_opcode_count(&clif, "jump"), 0, "{clif}");
        }
        for (name, source) in [
            ("pext64_mask0", "unsigned long f(unsigned long x) { return __builtin_pext64(x, 0UL); }"),
            ("pdep64_mask0", "unsigned long f(unsigned long x) { return __builtin_pdep64(x, 0UL); }"),
            ("pext64_maskall", "unsigned long f(unsigned long x) { return __builtin_pext64(x, ~0UL); }"),
            ("pdep64_maskall", "unsigned long f(unsigned long x) { return __builtin_pdep64(x, ~0UL); }"),
            ("pext32_mask0", "unsigned f(unsigned x) { return __builtin_pext32(x, 0U); }"),
            ("pdep32_maskall", "unsigned f(unsigned x) { return __builtin_pdep32(x, ~0U); }"),
            ("pext64_zero_src", "unsigned long f(unsigned long m) { return __builtin_pext64(0UL, m); }"),
            ("pdep32_zero_src", "unsigned f(unsigned m) { return __builtin_pdep32(0U, m); }"),
        ] {
            let clif = clif_for_first_function(source);
            let total = instruction_count(&clif);
            assert!(total <= 8, "{name} identity/zero case emitted {total}:\n{clif}");
            assert_eq!(clif_opcode_count(&clif, "select"), 0, "{clif}");
            assert_eq!(clif_opcode_count(&clif, "brif"), 0, "{clif}");
        }
        for (name, source, looped) in [
            ("pext64_sparse", "unsigned long f(unsigned long x) { return __builtin_pext64(x, 0x80000000000000f5UL); }", false),
            ("pdep64_sparse", "unsigned long f(unsigned long x) { return __builtin_pdep64(x, 0x80000000000000f5UL); }", false),
            ("pext32_sparse", "unsigned f(unsigned x) { return __builtin_pext32(x, 0x800000f5U); }", false),
            ("pext64_dense", "unsigned long f(unsigned long x) { return __builtin_pext64(x, 0xf0f00ff033cc55aaUL); }", true),
            ("pdep64_dense", "unsigned long f(unsigned long x) { return __builtin_pdep64(x, 0xf0f00ff033cc55aaUL); }", true),
            ("pdep32_dense", "unsigned f(unsigned x) { return __builtin_pdep32(x, 0xf0f033ccU); }", true),
        ] {
            let clif = clif_for_first_function(source);
            let total = instruction_count(&clif);
            assert!(total <= 64, "{name} emitted {total} instructions:\n{clif}");
            let selects = clif_opcode_count(&clif, "select");
            if looped {
                assert!(selects <= 2, "{name} unrolled dense mask selects:\n{clif}");
                assert!(clif_opcode_count(&clif, "brif") >= 1,
                    "{name} should use the bounded loop:\n{clif}");
            } else {
                assert!((1..=8).contains(&selects),
                    "{name} sparse mask select count {selects}:\n{clif}");
                assert_eq!(clif_opcode_count(&clif, "brif"), 0,
                    "{name} should unroll only set bits:\n{clif}");
            }
        }
        let benchmark = r#"
            unsigned long pext64(unsigned long x, unsigned long m) { return __builtin_pext64(x, m); }
            unsigned long pdep64(unsigned long x, unsigned long m) { return __builtin_pdep64(x, m); }
        "#;
        let object = compile_source(benchmark).unwrap();
        assert!(object.len() < 4096,
            "bounded PEXT/PDEP lowering should keep the object compact: {} bytes", object.len());
    }

    #[test]
    fn initialized_scalar_locals_do_not_emit_redundant_zero_stores() {
        let clif = clif_for_first_function(
            "int f(int x){ int a=x; int b=x; int c=x; int d=x; return a+b+c+d; }",
        );
        assert_eq!(clif_opcode_count(&clif, "store"), 5, "{clif}");
        assert_eq!(clif_opcode_count(&clif, "stack_addr"), 13, "{clif}");

        let mixed = clif_for_first_function(
            "int f(int x){ int a=x; int *p=&a; double d=1.5; float q=2.0f; \
             return a+*p+(int)d+(int)q; }",
        );
        assert_eq!(clif_opcode_count(&mixed, "store"), 5, "{mixed}");
    }

    #[test]
    fn uninitialized_scalar_keeps_deterministic_zero_store() {
        let uninitialized = clif_for_first_function("int f(void){ int a; return a; }");
        assert_eq!(clif_opcode_count(&uninitialized, "store"), 1, "{uninitialized}");

        let mixed = clif_for_first_function(
            "int f(int x){ int a; int b=x; return a+b; }",
        );
        assert_eq!(clif_opcode_count(&mixed, "store"), 3, "{mixed}");
    }

    #[test]
    fn local_character_array_string_zero_tail_uses_bounded_bulk_fill() {
        for (size, max_stores) in
            [(3usize, 2usize), (256, 40), (257, 40), (4096, 4)]
        {
            let clif = clif_for_first_function(&format!(
                "int f(void){{ char buf[{size}]=\"x\"; return buf[0]+buf[{}]; }}",
                size - 1
            ));
            let stores = clif_opcode_count(&clif, "store");
            assert!(stores <= max_stores, "size {size}: {stores} stores\n{clif}");
            if size == 4096 {
                assert_eq!(stores, 1, "{clif}");
                assert_eq!(clif_opcode_count(&clif, "call"), 1, "{clif}");
            }
        }
        let small = clif_for_first_function(
            "int f(void){ char buf[3]=\"x\"; return buf[0]+buf[2]; }",
        );
        assert_eq!(clif_opcode_count(&small, "store"), 2, "{small}");
        assert_eq!(clif_opcode_count(&small, "call"), 0, "{small}");
    }

    #[test]
    fn volatile_local_character_array_string_keeps_element_stores_bounded() {
        let clif = clif_for_first_function(
            "void f(void){ volatile char buf[4096]=\"x\"; (void)buf[4095]; }",
        );
        assert!(!clif.contains("memset"), "{clif}");
        assert_eq!(clif_opcode_count(&clif, "call"), 0, "{clif}");
        let stores = clif_opcode_count(&clif, "store");
        assert!(stores <= 4, "{stores} stores\n{clif}");
        assert!(clif.contains("volatile"), "{clif}");
    }

    #[test]
    fn gnu_overaligned_static_objects_preserve_elf_alignment() {
        use object::{Object, ObjectSection, ObjectSymbol};
        let source = "struct S { int x; } __attribute__((aligned(32))); struct S a = { 7 }; union U { int x; char c; } __attribute__((aligned(64))); union U b;";
        let bytes = compile_source(source).unwrap();
        let elf = object::File::parse(bytes.as_slice()).unwrap();
        for (name, alignment) in [("a", 32u64), ("b", 64u64)] {
            let symbol = elf.symbols().find(|s| s.name().ok() == Some(name)).unwrap();
            let section = elf.section_by_index(symbol.section_index().unwrap()).unwrap();
            assert_eq!(symbol.size(), alignment);
            assert!(section.align() >= alignment);
            assert_eq!(symbol.address() % alignment, 0);
        }
    }

    #[test]
    fn gnu_overaligned_stack_and_abi_fail_closed() {
        let prefix = "struct S { int x; } __attribute__((aligned(32))); ";
        let local = format!("{prefix}int f(void) {{ struct S s = {{7}}; return s.x; }}");
        assert!(compile_source(&local).unwrap_err().contains("stack realignment"));
        let by_value = format!("{prefix}int f(struct S s) {{ return s.x; }}");
        assert!(compile_source(&by_value).unwrap_err().contains("over-aligned stack transport"));
    }

    #[test]
    fn gnu_aligned_register_aggregates_use_only_occupied_eightbytes() {
        let param = clif_for_first_function(
            "struct One { long x; } __attribute__((aligned(16))); \
             long second(struct One a, long y) { return a.x + y; }",
        );
        assert!(param.starts_with("function u0:0(i64, i64) -> i64"), "{param}");
        let result = clif_for_first_function(
            "struct One { long x; } __attribute__((aligned(16))); \
             struct One make_one(long x) { struct One a = {x}; return a; }",
        );
        assert!(result.starts_with("function u0:0(i64) -> i64"), "{result}");
    }

    #[test]
    fn native_goto_compiles_direct_forward_backward_and_label_chains() {
        for source in [
            "int f(int x) { if(x) goto done; x=3; done: return x; }",
            "int f(int x) { again: x=x-1; if(x>0) goto again; return x; }",
            "int f(void) { goto second; first: return 1; second: third: return 2; }",
            "int f(void) { int x=3; if(x) goto done; x=7; done: return x; }",
            "int f(void) { return 1; after: return 2; }",
        ] {
            compile_source(source).unwrap_or_else(|why| panic!("{why}: {source}"));
        }
    }

    #[test]
    fn native_goto_supports_skipped_local_storage_and_nested_compound_labels() {
        for source in [
            "int f(void) { goto done; int y=3; done: y=7; return y; }",
            "int f(void) { goto done; int a[3]; done: a[2]=7; return a[2]; }",
            "int f(void) { goto inner; { int y=3; inner: y=7; return y; } }",
            "int f(void) { goto inner; { int x=4; { inner: x=2; } } return 0; }",
        ] {
            compile_source(source).unwrap_or_else(|why| panic!("{why}: {source}"));
        }
    }

    #[test]
    fn native_goto_supports_nested_if_and_loop_labels() {
        for source in [
            "int f(int x) { goto done; if(x) { done: return 2; } return 0; }",
            "int f(int x) { if(x) here: return 3; goto here; }",
            "int f(void) { goto here; while(0) { here: return 3; } return 0; }",
            "int f(void) { goto here; do { here: return 4; } while(0); return 0; }",
            "int f(void) { goto here; for(int i=0;i<2;i++) { here: i=1; break; } return 5; }",
            "int f(void) { if(1) goto here; while(0) { here: break; } return 3; }",
        ] {
            compile_source(source).unwrap_or_else(|why| panic!("{why}: {source}"));
        }
    }

    #[test]
    fn native_goto_supports_switch_arm_labels_and_no_case_switch() {
        for source in [
            "int f(int x) { goto done; switch(x) {case 1: done: return 2; default: return 0;} }",
            "int f(int x) { goto done; switch(x) {done: return 2;} return 0; }",
            "int f(int x) { goto done; switch(x) {case 1: while(x) {done: return 2;} break;} return 0; }",
            "int f(int x) { switch(x) {case 1: goto done; case 2: done: return 2;} return 0; }",
        ] {
            compile_source(source).unwrap_or_else(|why| panic!("{why}: {source}"));
        }
    }

    #[test]
    fn nested_unreachable_compound_goto_planning_is_linear() {
        let source = |depth: usize| {
            let mut nested = String::from("L: return 1;");
            for _ in 0..depth {
                nested = format!("{{ {nested} }}");
            }
            format!("int f(void) {{ goto L; {nested} }}")
        };
        let measure = |depth| {
            reset_entry_fact_visits();
            compile_source(&source(depth)).unwrap();
            entry_fact_visits()
        };
        let depth4 = measure(4);
        let depth8 = measure(8);
        let depth16 = measure(16);
        // Entry facts are planned once per statement node: each doubling of
        // the compound depth adds exactly the new nodes instead of rescanning
        // all enclosing subtrees (the old repeated walk visits d+(d-1)+...,
        // e.g. 136 compound nodes at depth 16 and 528 at depth 32).
        assert_eq!(depth8 - depth4, 4);
        assert_eq!(depth16 - depth8, 8);
        assert!(depth16 <= 24, "depth16 visits = {depth16}");
    }

    #[test]
    fn nested_switch_entry_facts_preserve_case_ownership() {
        for source in [
            "int f(int x, int y) { switch (x) { case 0: switch (y) { case 1: return 3; default: return 5; } case 1: return 7; default: return 9; } }",
            "int f(int x) { goto L; switch (x) { case 0: switch (x) { default: return 1; } L: return 2; default: return 3; } }",
            "int f(int x) { goto L; { { L: return x; } } }",
        ] {
            compile_source(source).unwrap_or_else(|error| panic!("{source}: {error}"));
        }
    }

    #[test]
    fn native_goto_dead_control_exits_do_not_require_fallback_return() {
        for source in [
            "int f(void) { goto inside; if(0) { inside: return 11; } }",
            "int f(void) { goto inside; while(0) { inside: return 12; } }",
            "int f(void) { goto inside; do { inside: return 13; } while(0); }",
            "int f(void) { goto inside; for(int i=0;i<3;i++) { inside: return 14; } }",
            "int f(void) { goto inside; switch(0) { case 0: inside: return 15; } }",
            "int f(void) { goto inside; switch(0) { inside: return 16; } }",
        ] {
            compile_source(source).unwrap_or_else(|why| panic!("{why}: {source}"));
        }
    }

    #[test]
    fn implicit_void_and_main_returns_skip_cfg_rebuilds() {
        reset_cfg_rebuilds();
        let source = concat!(
            "extern void use(int); ",
            "void empty(void) {} ",
            "void branch(int x) { if (x) use(x); } ",
            "void void_dead_goto(void) { goto inside; if (0) { inside: return; } } ",
            "void void_dead_case(void) { goto inside; switch (0) { case 0: inside: return; } } ",
            "int terminated(int x) { if (x) return 1; return 0; } ",
            "int dead_goto(int x) { goto inside; if (0) { inside: return x; } } ",
            "int dead_case(int x) { goto inside; switch (0) { case 0: inside: return x; } } ",
            "int main(void) { int x = 1; if (x) { } }"
        );
        compile_source(source).expect("mixed implicit-return TU");
        // Only the two non-void non-main functions with unreachable lexical
        // exits need entry-rooted CFG reachability.
        assert_eq!(cfg_rebuilds(), 2);
    }

    #[test]
    fn void_and_main_fallthrough_terminate_without_cfg_trap() {
        reset_cfg_rebuilds();
        for source in [
            "void f(void) {}",
            "void f(int x) { if (x) { int y = x + 1; (void)y; } }",
            "void f(void) { goto inside; if (0) { inside: return; } }",
            "void f(void) { goto inside; switch (0) { case 0: inside: return; } }",
            "void f(int x) { goto inside; while (x) { inside: if (x > 1) break; x = x + 1; } }",
        ] {
            let clif = clif_for_first_function(source);
            assert_eq!(clif_opcode_count(&clif, "trap"), 0, "{source}: {clif}");
            assert!(clif_opcode_count(&clif, "return") >= 1, "{source}: {clif}");
        }
        let main = clif_for_first_function("int main(void) { int x = 1; if (x) { } }");
        assert_eq!(clif_opcode_count(&main, "trap"), 0, "{main}");
        assert!(clif_opcode_count(&main, "return") >= 1, "{main}");
        let main_dead = clif_for_first_function(
            "int main(void) { goto inside; if (0) { inside: return 11; } }",
        );
        assert_eq!(clif_opcode_count(&main_dead, "trap"), 0, "{main_dead}");
        assert_eq!(clif_opcode_count(&main_dead, "return"), 2, "{main_dead}");
        // Non-void fallthrough still uses CFG reachability and traps its
        // disconnected synthetic exit instead of reporting a missing return.
        let dead_int = clif_for_first_function(
            "int f(void) { goto inside; if (0) { inside: return 11; } }",
        );
        assert_eq!(clif_opcode_count(&dead_int, "trap"), 1, "{dead_int}");
        assert_eq!(cfg_rebuilds(), 1);
    }

    #[test]
    fn native_reachable_end_still_rejects_missing_return() {
        for source in [
            "int f(int x) { if(x) return 1; }",
            "int f(int x) { if(x) goto inside; return 1; while(x) { inside: if(x==2) return 2; break; } }",
            "int f(int x) { switch (x) { case 1: return 1; default: break; } }",
            "int f(int x) { goto end; end: if (x) return 1; }",
        ] {
            let error = compile_source(source).unwrap_err();
            assert!(error.contains("may reach its end without a return"), "{error}: {source}");
        }
    }

    #[test]
    fn sysv_gp_only_variadic_printf_emits_zero_al_tail_thunk() {
        use object::{Object, ObjectSymbol};
        let source = concat!(
            "extern int printf(const char *fmt, ...); ",
            "int main(void) { printf(\"Hello, %s!\\n\", \"world\"); return 0; }"
        );
        let bytes = compile_source(source).expect("GP-only SysV printf call");
        let elf = object::File::parse(bytes.as_slice()).expect("ELF");
        let names = elf.symbols().filter_map(|symbol| symbol.name().ok())
            .collect::<Vec<_>>();
        assert!(names.contains(&"printf"), "must retain real libc relocation target");
        assert!(names.iter().any(|name| name.starts_with("__mini_c_sysv_gpvar_")),
            "missing local varargs thunk symbol");
        assert!(bytes.windows(3).any(|w| w == [0x31, 0xc0, 0xe9]),
            "expected xor eax,eax; jmp rel32 ABI tail thunk");
    }

    #[test]
    fn sysv_variadic_sse_thunk_sets_al_register_count() {
        let one = concat!(
            "extern int printf(const char *, ...); ",
            "int main(void) { printf(\"%f\", 1.25); return 0; }"
        );
        let one = compile_source(one).expect("one SSE variadic argument");
        assert!(one.windows(3).any(|w| w == [0xb0, 0x01, 0xe9]),
            "one SSE argument needs mov al,1; jmp rel32");

        let many = concat!(
            "extern int printf(const char *, ...); ",
            "int main(void) { ",
            "printf(\"%f%f%f%f%f%f%f%f%f\", ",
            "1.0,2.0,3.0,4.0,5.0,6.0,7.0,8.0,9.0); return 0; }"
        );
        let many = compile_source(many).expect("nine SSE arguments, eight in registers");
        assert!(many.windows(3).any(|w| w == [0xb0, 0x08, 0xe9]),
            "AL count must saturate at eight XMM registers");

        assert!(compile_source(
            "extern int printf(const char *, ...); int main(void) { float x=2.25f; \
             return printf(\"%f\", x); }"
        ).is_ok(), "default FP promotions must produce a double argument");
    }

    #[test]
    fn sysv_gp_variadic_callers_can_pass_stack_arguments() {
        let source = concat!(
            "extern int printf(const char *fmt, ...); ",
            "int main(void) { ",
            "printf(\"%s %d %d %d %d %d %d\\n\", \"x\", 1, 2, 3, 4, 5, 6); ",
            "return 0; }"
        );
        assert!(!compile_source(source).unwrap().is_empty());
    }

    #[test]
    fn indirect_sysv_variadic_call_emits_tail_thunk() {
        let source = concat!(
            "extern int printf(const char *, ...); ",
            "int main(void) { int (*p)(const char *, ...) = printf; ",
            "return p(\"%s\", \"word\"); }"
        );
        let bytes = compile_source(source).expect("indirect SysV variadic call");
        assert!(bytes.windows(4).any(|w| w == [0x31, 0xc0, 0xff, 0xe2]),
            "expected xor eax,eax; jmp rdx with target after two GP arguments");
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn gcc_variadic_stack_aggregate_interop() {
        use std::{fs, process::Command};
        let dir = std::env::temp_dir().join(format!("mini-c-vararg-abi-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let object = compile_source(concat!(
            "struct S {long x[3];}; ",
            "int g(int (*f)(int,...)) {struct S s={{11,22,33}}; ",
            "return f(1,2,3,4,5,6,s,77);}"
        )).unwrap();
        fs::write(dir.join("caller.o"), object).unwrap();
        fs::write(dir.join("callee.c"), r#"
#include <stdarg.h>
struct S { long x[3]; };
extern int g(int (*f)(int,...));
static int check(int n, ...) {
    va_list ap;
    va_start(ap,n);
    int ok = n == 1;
    for (int i=2;i<=6;i++) if (va_arg(ap,int)!=i) ok=0;
    struct S s=va_arg(ap,struct S);
    int tail=va_arg(ap,int);
    va_end(ap);
    return !(ok && s.x[0]==11 && s.x[1]==22 && s.x[2]==33 && tail==77);
}
int main(void) { return g(check); }
"#).unwrap();
        let link = Command::new("gcc").current_dir(&dir)
            .args(["caller.o", "callee.c", "-o", "check"]).output().unwrap();
        assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
        let status = Command::new(dir.join("check")).status().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(status.success(), "GCC variadic callee returned {status}");
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn gcc_variadic_aggregate_register_and_return_interop() {
        use std::{fs, process::Command};
        let dir = std::env::temp_dir().join(format!("mini-c-vararg-return-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let object = compile_source(concat!(
            "struct M {double x; long y;}; struct B {long x[3];}; ",
            "extern struct M mixed(int,...); extern struct B big(int,...); ",
            "int g(void) {struct M m={1.25,42}; struct M r=mixed(7,m,2.5); ",
            "struct B b=big(9,m); ",
            "return !(r.x==3.75 && r.y==49 && b.x[0]==9 && b.x[1]==42 && b.x[2]==125);}"
        )).unwrap();
        fs::write(dir.join("caller.o"), object).unwrap();
        fs::write(dir.join("callee.c"), r#"
#include <stdarg.h>
struct M { double x; long y; };
struct B { long x[3]; };
struct M mixed(int n, ...) {
    va_list ap; va_start(ap,n);
    struct M m=va_arg(ap,struct M);
    double d=va_arg(ap,double);
    va_end(ap);
    return (struct M){m.x+d,m.y+n};
}
struct B big(int n, ...) {
    va_list ap; va_start(ap,n);
    struct M m=va_arg(ap,struct M);
    va_end(ap);
    return (struct B){{n,m.y,(long)(m.x*100)}};
}
extern int g(void);
int main(void) { return g(); }
"#).unwrap();
        let link = Command::new("gcc").current_dir(&dir)
            .args(["caller.o", "callee.c", "-o", "check"]).output().unwrap();
        assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
        let status = Command::new(dir.join("check")).status().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(status.success(), "GCC aggregate ABI returned {status}");
    }

    #[test]
    fn c99_inline_external_definition_depends_on_all_file_declarations() {
        use object::{Object, ObjectSymbol};
        for (source, defined) in [
            ("inline int f(void){return 1;} int g(void){return f();}", false),
            ("inline int f(void); inline int f(void){return 1;} int g(void){return f();}", false),
            ("extern inline int f(void){return 1;}", true),
            ("int f(void); inline int f(void){return 1;}", true),
            ("inline int f(void){return 1;} extern inline int f(void);", true),
            ("inline int f(void){return 1;} int g(void){return f();} int f(void);", true),
        ] {
            let bytes = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            let elf = object::File::parse(bytes.as_slice()).unwrap();
            let symbol = elf.symbols().find(|s| s.name().ok() == Some("f")).expect("f symbol");
            assert_eq!(!symbol.is_undefined(), defined, "{source}");
            if defined { assert!(symbol.is_global(), "{source}"); }
        }
        let bytes = compile_source("static inline int f(void){return 1;} int g(void){return f();}").unwrap();
        let elf = object::File::parse(bytes.as_slice()).unwrap();
        let f = elf.symbols().find(|s| s.name().ok() == Some("f")).unwrap();
        assert!(!f.is_undefined() && !f.is_global());
    }

    #[test]
    fn glibc_late_asm_label_precedes_first_elf_import() {
        use object::{Object, ObjectSection, ObjectSymbol};
        let source = concat!(
            "extern int localput(const char *); ",
            "extern int localput(const char *) __asm__(\"puts\"); ",
            "int main(void) { return localput(\"hello\") < 0; }"
        );
        let obj = compile_source(source).expect("compatible late asm label");
        let elf = object::File::parse(obj.as_slice()).expect("valid ELF");
        let names = elf.symbols().filter_map(|symbol| symbol.name().ok())
            .collect::<Vec<_>>();
        assert!(names.contains(&"puts"), "expected actual extern link name");
        assert!(!names.contains(&"localput"), "source name is not an ELF symbol");
        assert!(elf.sections().flat_map(|s| s.relocations()).any(|(_, relocation)|
            match relocation.target() {
                object::RelocationTarget::Symbol(index) =>
                    elf.symbol_by_index(index).ok()
                        .and_then(|symbol| symbol.name().ok()) == Some("puts"),
                _ => false,
            }
        ), "direct call must relocate to renamed imported symbol");
    }

    #[test]
    fn glibc_late_asm_label_before_definition_is_used() {
        // The import is registered only once all prototypes preceding the
        // function body have been seen, not at the first unlabelled prototype.
        let source = concat!(
            "extern int alias(const char *); ",
            "extern int alias(const char *) __asm__(\"puts\"); ",
            "int main(void) { alias(\"ok\"); return 0; }"
        );
        assert!(!compile_source(source).unwrap().is_empty());
    }

    #[test]
    fn variadic_aggregate_results() {
        for source in [
            "struct S {int x;}; extern struct S f(int, ...); int g(void) {return f(1,2).x;}",
            "struct S {long x[3];}; extern struct S f(int, ...); int g(void) {struct S s=f(1,2); return s.x[0];}",
            "struct S {long x[3];}; int g(struct S (*f)(int,...)) {struct S s=f(1,2); return s.x[0];}",
        ] {
            assert!(!compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}")).is_empty());
        }
    }

    #[test]
    fn scalar_and_aggregate_variadic_calls_supported() {
        compile_source("struct S {long x[3];}; int g(int (*f)(int,...)) {struct S s={{1,2,3}}; return f(1,2,3,4,5,6,s,7);}")
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(compile_source(
            "extern int printf(const char *, ...); int main(void) { return printf(\"%s\", \"hi\"); }"
        ).is_ok());
        assert!(compile_source(
            "int invoke(int (*callback)(const char *, ...)) { return callback(\"%s\", \"hi\"); }"
        ).is_ok());
        for source in [
            "struct S {int x;}; extern int f(struct S, ...); int g(void) {struct S s={1}; return f(s,2);}",
            "struct S {double x; long y;}; extern int f(int, ...); int g(void) {struct S s={1.0,2}; return f(1,s);}",
            "struct S {long x[3];}; extern int f(int, ...); int g(void) {struct S s={{1,2,3}}; return f(1,s);}",
        ] {
            compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        }
        assert!(compile_source(
            "extern int puts(const char *); int main(void) { return puts(\"hello\"); }"
        ).is_ok());
    }

    #[test]
    fn external_assembler_alias_is_the_actual_elf_symbol() {
        use object::{Object, ObjectSection, ObjectSymbol};
        let source = concat!(
            "extern int localput(const char *) __asm__(\"\" \"puts\"); ",
            "int main(void) { localput(\"hello from alias\"); return 0; }"
        );
        let obj = compile_source(source).expect("compile source-level alias");
        let elf = object::File::parse(obj.as_slice()).expect("valid ELF object");
        let symbols = elf.symbols().filter_map(|s| s.name().ok().map(str::to_owned))
            .collect::<Vec<_>>();
        assert!(symbols.iter().any(|s| s == "puts"), "{symbols:?}");
        assert!(!symbols.iter().any(|s| s == "localput"), "{symbols:?}");
        assert!(elf.sections().flat_map(|section| section.relocations())
            .any(|(_, relocation)| match relocation.target() {
                object::RelocationTarget::Symbol(index) =>
                    elf.symbol_by_index(index).ok()
                        .and_then(|symbol| symbol.name().ok()) == Some("puts"),
                _ => false,
            }), "expected call relocation targeting true external symbol 'puts'");
    }

    #[test]
    fn later_glibc_asm_link_name_rebinds_unreferenced_prototype() {
        use object::{Object, ObjectSection, ObjectSymbol};
        let src = concat!(
            "extern int localput(const char *); ",
            "extern int localput(const char *) __asm__(\"puts\"); ",
            "int main(void) { return localput(\"alias override\"); }"
        );
        let bytes = compile_source(src).expect("late asm label should retarget unused prototype");
        let elf = object::File::parse(bytes.as_slice()).expect("valid ELF");
        assert!(elf.sections().flat_map(|section| section.relocations())
            .any(|(_, relocation)| match relocation.target() {
                object::RelocationTarget::Symbol(index) =>
                    elf.symbol_by_index(index).ok()
                        .and_then(|symbol| symbol.name().ok()) == Some("puts"),
                _ => false,
            }), "call relocation must use the later assembler alias");

        // The real glibc scanf prototypes use a variadic asm alias.
        let src = concat!(
            "extern int fscanf(void *, const char *, ...); ",
            "extern int fscanf(void *, const char *, ...) __asm__(\"__isoc23_fscanf\"); ",
            "int main(void) { return 0; }"
        );
        assert!(compile_source(src).is_ok());
    }

    #[test]
    fn late_asm_alias_rebinds_deferred_function_pointer_relocations() {
        use object::{Object, ObjectSection, ObjectSymbol};
        let src = concat!(
            "extern int localput(const char *); ",
            "int (*callback)(const char *) = localput; ",
            "extern int localput(const char *) __asm__(\"puts\"); ",
            "int main(void) { return callback(\"hello\"); }"
        );
        let bytes = compile_source(src).expect("late alias in global pointer initializer");
        let elf = object::File::parse(bytes.as_slice()).expect("valid ELF");
        assert!(elf.sections().flat_map(|section| section.relocations())
            .any(|(_, relocation)| match relocation.target() {
                object::RelocationTarget::Symbol(index) =>
                    elf.symbol_by_index(index).ok()
                        .and_then(|symbol| symbol.name().ok()) == Some("puts"),
                _ => false,
            }), "deferred pointer relocation must use the actual ELF alias");
    }

    #[test]
    fn late_asm_alias_after_native_body_is_rejected() {
        let src = concat!(
            "extern int f(void); ",
            "int use(void) { return f(); } ",
            "extern int f(void) __asm__(\"other\");"
        );
        let error = compile_source(src).unwrap_err();
        assert!(error.contains("conflicting assembler linkage name"), "{error}");
    }

    #[test]
    fn external_assembler_alias_keeps_function_pointer_relocations() {
        use object::{Object, ObjectSection, ObjectSymbol};
        let source = concat!(
            "extern int c_library_name(const char *) __asm__(\"puts\"); ",
            "int (*callback)(const char *) = c_library_name; ",
            "int main(void) { return callback(\"alias\") < 0; }"
        );
        let obj = compile_source(source).expect("compile alias address relocation");
        let elf = object::File::parse(obj.as_slice()).expect("valid ELF object");
        assert!(elf.sections().flat_map(|section| section.relocations())
            .any(|(_, relocation)| match relocation.target() {
                object::RelocationTarget::Symbol(index) =>
                    elf.symbol_by_index(index).ok()
                        .and_then(|symbol| symbol.name().ok()) == Some("puts"),
                _ => false,
            }), "function pointer initializer should use the alias link-name");
    }

    #[test]
    fn unused_hosted_prototypes_do_not_require_unimplemented_native_abis() {
        let src = concat!(
            "struct Cookie { long first; long second; }; ",
            "extern struct Cookie cookie_open(struct Cookie); ",
            "extern int cookie_consume(struct Cookie); ",
            "extern double hosted_math(double); ",
            "extern _Float128 hosted_quad(_Float128); ",
            "int main(void) { return 0; }"
        );
        let object = compile_source(src).expect("unused hosted prototypes are type-checked only");
        assert_eq!(&object[..4], b"\x7fELF");

        // The supported subset of unrelated external calls still emits
        // real relocations and must not be skipped.
        assert!(compile_source(
            "extern int puts(const char *); int main(void) { return puts(\"hi\"); }"
        ).is_ok());
    }

    #[test]
    fn used_hosted_prototype_does_not_get_an_incorrect_native_signature() {
        // INTEGER-class aggregate imports are now legal, including function
        // addresses; the independent GCC link tests verify their machine ABI.
        let src = concat!(
            "struct Cookie { long first; long second; }; ",
            "extern struct Cookie cookie_open(void); ",
            "int main(void) { cookie_open(); return 0; }"
        );
        assert!(compile_source(src).is_ok());

        let src = concat!(
            "struct Cookie { long first; long second; }; ",
            "extern int cookie_consume(struct Cookie); ",
            "int main(void) { return &cookie_consume != 0; }"
        );
        assert!(compile_source(src).is_ok());

        // MEMORY-class aggregate imports use hidden return slots regardless
        // of object size; no arbitrary 4 KiB ABI ceiling remains.
        let src = concat!(
            "struct Large { long first; long second; long third; }; ",
            "extern struct Large large_open(void); ",
            "int main(void) { large_open(); return 0; }"
        );
        assert!(compile_source(src).is_ok());
        let src = concat!(
            "struct Huge { long entries[600]; }; ",
            "extern struct Huge huge_open(void); ",
            "int main(void) { huge_open(); return 0; }"
        );
        assert!(compile_source(src).is_ok());

        // Declarations must still agree semantically even if Cranelift
        // cannot materialize their signatures.
        assert!(compile_source(
            "extern double hosted(double); extern double hosted(int); int main(void) { return 0; }"
        ).is_err());
    }

    #[test]
    fn compiles_simple_arithmetic_to_native_object() {
        let obj = compile_source("int main(void) { int x = 2; x = x * 3 + 1; return x; }").unwrap();
        assert!(obj.len() > 128, "expected nontrivial ELF object");
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn compiles_hosted_runtime_builtins_without_source_declarations() {
        for source in [
            "void f(void) { __builtin_abort(); }",
            "void f(void) { __builtin_exit(7); }",
        ] {
            assert!(!compile_source(source).unwrap().is_empty());
        }
    }

    #[test]
    fn compiles_functions_calls_recursive_control_flow() {
        let src = "int fact(int n) { if (n <= 1) return 1; return n * fact(n - 1); }\
                   int main(void) { return fact(5); }";
        assert!(!compile_source(src).unwrap().is_empty());
    }

    #[test]
    fn compiles_nested_loops_break_continue_and_shadowing() {
        let src = "int f(int limit) { int x = 0; while (x < limit) { \
                   { int x = 3; if (x == 0) break; } \
                   x = x + 1; if (x == 2) continue; if (x == 8) break; \
                   } return x; } int main(void) { return f(10); }";
        assert!(!compile_source(src).unwrap().is_empty());
    }

    #[test]
    fn emits_static_fp_literals() {
        compile_source("static float f=-1.5f+2.0f; static double d=3*2.5; struct S {double x;}; static struct S s={1.0/2.0}; int g(void){return f==0.5f && d==7.5 && s.x==0.5;}").unwrap();
        for source in [
            "float x = 1.25f; double y = 2.5; int main(void) { return x != 1.25f || y != 2.5; }",
            "struct S { float x; double y; }; struct S s = {1.25f, 2.5}; int main(void) { return s.x != 1.25f || s.y != 2.5; }",
        ] {
            let object = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn emits_qualified_aggregate_initializers_and_copy() {
        let sources = [
            "struct Pair { int x; int y; }; const struct Pair global = {3,4}; int main(void) { return global.x + global.y - 7; }",
            "struct Pair { int x; int y; }; int main(void) { struct Pair src={3,4}; const struct Pair dst=src; return dst.x + dst.y - 7; }",
            "struct S { int matrix[2][2]; }; const struct S global = {{{1,2},{3,4}}}; int main(void) { return global.matrix[1][1] - 4; }",
            "struct S { int matrix[2][2]; }; int main(void) { const struct S local = {{{1,2},{3,4}}}; return local.matrix[1][1] - 4; }",
            "const int numbers[3] = {4,5,6}; int main(void) { return numbers[1] - 5; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap_or_else(|e|
                panic!("qualified aggregate lowering failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn emits_const_character_array_initializers() {
        let sources = [
            "const char global[] = \"abc\"; int main(void) { return global[1] - 98; }",
            "int main(void) { const char local[3] = \"hi\"; return local[0] - 104; }",
            "struct Record { const char text[5]; }; struct Record global = {\"test\"}; int main(void) { return global.text[1] - 101; }",
            "struct Record { const char text[5]; }; int main(void) { struct Record local = {\"test\"}; return local.text[1] - 101; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap_or_else(|e|
                panic!("qualified character array lowering failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn emits_short_local_global_and_parameter_types() {
        let sources = [
            "short global = 7; int main(void) { short local = global; return local - 7; }",
            "int add(short x, unsigned short y) { return x + y; } int main(void) { return add(-3, 9) - 6; }",
            "int main(void) { short x = -3; unsigned short y = 4; x += y; return x - 1; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap_or_else(|e|
                panic!("short codegen failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn handles_unsigned_and_long_conversions() {
        let src = "unsigned long a(unsigned long x, unsigned int y) { \
                   return x + y * 2; } int main(void) { return a(50,3) == 56; }";
        assert!(!compile_source(src).unwrap().is_empty());
    }

    #[test]
    fn backend_supports_global_objects_and_rejects_incomplete_arrays() {
        assert!(!compile_source("int global = 3; int main(void) { return global; }").unwrap().is_empty());
        let error = compile_source("int main(void) { int a[]; return 0; }").unwrap_err();
        assert!(error.contains("incomplete"), "{error}");
    }

    #[test]
    fn compile_array_and_pointer_memory_operations() {
        let src = "int f(int *p, int n) { p[n] = 13; return *(p+n); } \
                   int main(void) { int a[3]; a[0]=2; a[1]=3; return f(a,2); }";
        let obj = compile_source(src).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
        let src = "int main(void) { int a[2][3]; a[1][2]=25; return a[1][2]; }";
        assert!(!compile_source(src).unwrap().is_empty());
    }

    #[test]
    fn rejects_fallthrough_in_non_main_nonvoid() {
        let error = compile_source("int f(int x) { if (x) return x; }").unwrap_err();
        assert!(error.contains("may reach its end"), "{error}");
        assert!(!compile_source("int main(void) { int x = 1; }").unwrap().is_empty());
    }

    #[test]
    fn implicit_function_designators_initialize_static_and_local_pointers() {
        let src = "int identity(int x) { return x; } \
                   int (*global)(int) = identity; \
                   struct WithCallback { int (*fn)(int); }; \
                   struct WithCallback callbacks[1] = {{identity}}; \
                   int main(void) { int (*local)(int) = identity; \
                       return local != 0 && global != 0; }";
        let obj = compile_source(src).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn emits_function_address_relocations_for_static_objects() {
        let source = "int identity(int x); \
                      int (*callback)(int) = &identity; \
                      struct Callback { int pad; int (*fn)(int); }; \
                      struct Callback holder = {7, &identity}; \
                      int (*table[2])(int) = {&identity, 0}; \
                      int identity(int x) { return x; }";
        let obj = compile_source(source).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
        use object::{Object, ObjectSection, ObjectSymbol};
        let file = object::File::parse(obj.as_slice()).expect("valid ELF");
        let identity_refs = file.sections().flat_map(|section| section.relocations())
            .filter(|(_, relocation)| match relocation.target() {
                object::RelocationTarget::Symbol(index) => file.symbol_by_index(index)
                    .ok().and_then(|symbol| symbol.name().ok()) == Some("identity"),
                _ => false,
            }).count();
        assert_eq!(identity_refs, 3, "expected scalar, struct and array function relocations");
    }

    #[test]
    fn compiles_local_global_and_member_function_pointer_calls() {
        let examples = [
            "int twice(int v) { return v*2; } \
             int main(void) { int (*fp)(int) = twice; return fp(21)-42; }",
            "int plus(int v) { return v+1; } \
             int (*global)(int) = plus; int main(void) { return global(41)-42; }",
            "int plus(int v) { return v+1; } \
             struct Hooks { int (*call)(int); }; \
             struct Hooks hooks = {plus}; \
             int main(void) { return hooks.call(41)-42; }",
            "int plus(int v) { return v+1; } \
             int main(void) { return (*plus)(41)-42; }",
            "void side_effect(int *p) { *p = 42; } \
             int main(void) { int v=0; void (*fp)(int *) = side_effect; \
                 fp(&v); return v-42; }",
        ];
        for source in examples {
            let obj = compile_source(source).unwrap();
            assert_eq!(&obj[..4], b"\x7fELF");
        }
    }

    #[test]
    fn accepts_prototypes_before_definition_and_externals() {
        let src = "int add(int, int); int main(void) { return add(3,4); }\
                   int add(int x, int y) { return x + y; }";
        assert!(!compile_source(src).unwrap().is_empty());
    }
    #[test]
    fn accepts_completed_tag_in_redeclared_function_signature() {
        let src = "struct Node; int read(struct Node *p); \
                   struct Node { int value; }; \
                   int read(struct Node *p) { return p->value; }";
        assert!(!compile_source(src).unwrap().is_empty());
    }

    #[test]
    fn file_scope_tentative_struct_type_completes_without_object_redeclaration() {
        let source = "struct Node; struct Node global; \
                      struct Node { int value; }; \
                      int main(void) { global.value = 7; return global.value - 7; }";
        let obj = compile_source(source).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
        let incomplete = compile_source("struct Missing; struct Missing global;");
        assert!(incomplete.unwrap_err().contains("incomplete global object"));
        let external = compile_source("extern struct Missing external;");
        assert!(external.is_ok(), "{external:?}");
    }

    #[test]
    fn tentative_unknown_bound_global_array_defaults_to_one_element() {
        let src = "int a[]; int main(void) { a[0] = 7; return a[0] - 7; }";
        let obj = compile_source(src).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
        assert!(!compile_source("extern int a[];").unwrap().is_empty());
    }

    #[test]
    fn compiles_bitwise_integer_expressions() {
        let src = "int f(unsigned int x) { return (~x & 255) | (x ^ 23); }\
                   int g(int a, int b) { return (a & b) ^ (a | b); }";
        let obj = compile_source(src).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn emits_shift_operations_with_independent_integer_promotions() {
        let source = "int left(int x, long count) { return x << count; } \
             unsigned int logical(unsigned int x, int count) { return x >> count; } \
             int arithmetic(int x, unsigned long count) { return x >> count; } \
             int main(void) { return left(3,2)+logical(16,3)+arithmetic(-8,2); }";
        let obj = compile_source(source).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn compound_assignments_lower_to_single_lvalue_address() {
        let source = "int calls; int value=7; \
            int *next(void) { calls=calls+1; return &value; } \
            int main(void) { *next() &= 3; *next() |= 8; \
                *next() ^= 2; *next() <<= 1; *next() >>= 1; \
                return (calls == 5) && (value == 9); }";
        let obj = compile_source(source).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn compound_assignments_handle_narrow_lvalues_and_chains() {
        let source = "int main(void) { unsigned char byte=255; int x=7; \
            byte &= 15; byte <<= 1; byte >>= 2; \
            x ^= byte |= 1; return x; }";
        assert!(!compile_source(source).unwrap().is_empty());
    }

    #[test]
    fn compiles_arithmetic_compound_assignments_and_pointer_scaled_offsets() {
        let src = "int calls; int a[4]; int *p=a; \
                   int **slot(void) { calls += 1; return &p; } \
                   int main(void) { a[1]=17; a[2]=23; \
                       *slot() += 2; *slot() -= 1; \
                       return calls + *p; }";
        let obj = compile_source(src).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn compiles_unsigned_arithmetic_compound_assignments() {
        let src = "int main(void) { unsigned char c=250; int a=12; \
                   c += 10; c *= 3; c /= 2; c %= 7; \
                   a += 2; a -= 1; a *= 2; a /= 3; a %= 5; \
                   return c+a; }";
        assert!(!compile_source(src).unwrap().is_empty());
    }

    #[test]
    fn compiles_prefix_postfix_updates_without_recomputing_lvalue() {
        let source = "int calls; int value=3; \
            int *slot(void) { calls += 1; return &value; } \
            int main(void) { int old=(*slot())++; \
                int after=++*slot(); \
                return old+after+calls; }";
        let obj = compile_source(source).unwrap();
        assert_eq!(&obj[..4], b"\x7fELF");
    }

    #[test]
    fn compiles_pointer_increment_decrement_and_narrow_assignment_values() {
        let source = "struct Pair { int x; int y; }; \
            int main(void) { struct Pair a[3]; \
                struct Pair *p=a; p++; ++p; p--; \
                unsigned char c=0; int saved=(c=260); \
                return saved+c; }";
        assert!(!compile_source(source).unwrap().is_empty());
    }

    #[test]
    fn compiles_for_loops_with_continue_increment_and_nested_breaks() {
        let sources = [
            "int main(void) { int s=0; for(int i=0;i<5;i++) { if(i==2)continue; s+=i; } return s; }",
            "int main(void) { int i=0; for(;;) { i++; if(i==3)break; } return i; }",
            "int main(void) { int s=0; for(int i=0;i<3;i++) for(int j=0;j<4;j++) { if(j==2)continue; if(i==2)break; s+=i+j; } return s; }",
            "int main(void) { int i=7; for(int i=0;i<4;i++) {} return i; }",
        ];
        for source in sources {
            let obj = compile_source(source).unwrap();
            assert_eq!(&obj[..4], b"\x7fELF");
        }
    }

    #[test]
    fn compiles_comma_sequence_with_for_and_function_arguments() {
        let sources = [
            "int main(void) { int i=0; int j=0; int s=0; for (i=0,j=0; i<4; i++,j+=2) s+=i+j; return s; }",
            "int f(int a,int b) { return a+b; } int main(void) { int x=0; return f((x=3,x),4); }",
            "int main(void) { int x=0; int *p=0; return *(x=7,p=&x,p); }",
            "void mark(void) { return; } int main(void) { return (mark(), 7); }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap();
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn compiles_do_while_post_test_and_continue_targets() {
        let sources = [
            "int main(void) { int x=0; do { x++; } while(0); return x; }",
            "int main(void) { int i=0; int checks=0; do { i++; if(i==1)continue; } while (checks++, i<3); return i*10+checks; }",
            "int main(void) { int i=0; do { ++i; if(i==1)break; } while(i<10); return i; }",
            "int main(void) { int sum=0; for(int i=0;i<3;i++) { int j=0; do { ++j; if(j==2)continue; sum+=i+j; } while(j<3); } return sum; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap();
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn compiles_lazy_conditional_integer_pointer_and_void_branches() {
        let sources = [
            "int main(void) { int x=0; int y=1 ? ++x : ++x; return y+x; }",
            "int main(void) { int x=2; return 0 ? 20/(x-x) : 9; }",
            "int main(void) { int x=4; int *p=1 ? &x : 0; return *p; }",
            "void touch(void) { return; } int main(void) { 1 ? touch() : touch(); return 0; }",
            "int main(void) { int c=0; return c ? 2 : c ? 4 : 7; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap();
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }


    #[test]
    fn native_float_and_double_scalar_operations_emit_elf() {
        let sources = [
            "float f(float x) { return x*1.5f + 0.5f; } int main(void) { return f(2.0f)!=3.5f; }",
            "double f(double x) { return x/2.0-1.0; } int main(void) { return f(8.0)!=3.0; }",
            "int main(void) { double x=2.5; double y=3.5; return (x+y)!=6.0; }",
            "int main(void) { float x=1.5f; x+=2.0f; x++; return x!=4.5f; }",
            "int main(void) { double x=2.75; int n=(int)x; return n!=2; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap_or_else(|e|
                panic!("scalar FP lowering failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
        assert!(compile_source("long double f(void) { return 1.0L; }").is_err());
        let object = compile_source("double f(void) { return 0x1.8p+1; }").unwrap();
        assert_eq!(&object[..4], b"\x7fELF");
    }

    #[test]
    fn emits_sysv_memory_aggregate_arguments_and_hidden_sret() {
        let sources = [
            // SysV passes three eightbytes on the stack, including a
            // by-value copy which cannot alias the caller's original.
            "struct L { long a,b,c; }; \
             long sum(struct L x) { x.a+=3; return x.a+x.b+x.c; } \
             int main(void) { struct L x={2,5,11}; return sum(x)!=21 || x.a!=2; }",
            // The caller provides a hidden result pointer in RDI; a callee
            // consuming normal arguments must see them in shifted registers.
            "struct L { long a,b,c; }; \
             struct L make(long a,long b,long c) { \
                 struct L x={a,b,c}; return x; } \
             int main(void) { struct L x=make(7,11,13); \
                 return x.a!=7 || x.b!=11 || x.c!=13; }",
            "struct L { long a,b,c; }; \
             struct L roundtrip(struct L x) { x.c+=5; return x; } \
             int main(void) { struct L x={2,3,7}; x=roundtrip(x); \
                 return x.a!=2 || x.b!=3 || x.c!=12; }",
            // 20-byte object: Cranelift copies a rounded 24-byte stack
            // argument, so the source must have a padded temporary.
            "struct Odd { int a,b,c,d,e; }; \
             int sum(struct Odd x) { return x.a+x.b+x.c+x.d+x.e; } \
             int main(void) { struct Odd x={1,2,3,4,5}; return sum(x)!=15; }",
            "struct Odd { int a,b,c,d,e; }; \
             struct Odd echo(struct Odd x) { x.e+=2; return x; } \
             int main(void) { struct Odd x={1,2,3,4,5}; x=echo(x); \
                 return x.a!=1 || x.e!=7; }",
            // Six consumed GP registers force an otherwise two-register
            // aggregate wholly onto the outgoing stack.
            "struct P { long a,b; }; \
             long f(long a,long b,long c,long d,long e,long g,struct P p) { \
                 return a+b+c+d+e+g+p.a+p.b; } \
             int main(void) { struct P x={7,11}; \
                 return f(1,2,3,4,5,6,x)!=39; }",
            // A hidden sret consumes one GP register; an aggregate that
            // would otherwise fit at R9 must be stack-passed as a whole.
            "struct L { long a,b,c; }; struct P { long a,b; }; \
             struct L f(long a,long b,long c,long d,long e,struct P p) { \
                 struct L v={a+p.a,b+p.b,c+d+e}; return v; } \
             int main(void) { struct P x={7,11}; \
                 struct L v=f(1,2,3,4,5,x); \
                 return v.a!=8 || v.b!=13 || v.c!=12; }",
        ];
        for source in sources {
            let object = compile_source(source)
                .unwrap_or_else(|e| panic!("SysV MEMORY aggregate lowering failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

    #[test]
    fn emits_sse_and_mixed_aggregate_calls_and_returns() {
        let sources = [
            "struct F { float v; }; struct F echo(struct F p) { return p; } \
             int main(void) { struct F f; f.v=1.75f; f=echo(f); return f.v!=1.75f; }",
            "struct FF { float a,b; }; struct FF echo(struct FF p) { return p; } \
             int main(void) { struct FF f; f.a=1.25f; f.b=2.5f; \
                 f=echo(f); return f.a!=1.25f || f.b!=2.5f; }",
            "struct M { double d; long n; }; struct M echo(struct M p) { return p; } \
             int main(void) { struct M x; x.d=3.25; x.n=11; \
                 x=echo(x); return x.d!=3.25 || x.n!=11; }",
            "struct D { double a,b; }; struct D echo(struct D p) { return p; } \
             int main(void) { struct D x; x.a=2.0; x.b=5.0; \
                 x=echo(x); return x.a!=2.0 || x.b!=5.0; }",
            "struct M { long n; double d; }; struct M echo(struct M p) { return p; } \
             int main(void) { struct M x; x.n=7; x.d=2.5; \
                 x=echo(x); return x.n!=7 || x.d!=2.5; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap_or_else(|e|
                panic!("SSE aggregate ABI lowering failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
        assert!(compile_source(
            "struct D { double a,b; }; int f(double a,double b,double c,double d, \
             double e,double f,double g,struct D x) { return 0; }"
        ).is_ok(), "SSE register exhaustion must stack-pass the entire aggregate");
    }

    #[test]
    fn c99_f2_void_casts_evaluate_and_emit_object_without_void_value_type() {
        for source in [
            "int f(void) { int x=2; (void)(++x); return x; }",
            "int side(int *p) { *p += 3; return *p; } \
             int f(void) { int x=4; (void)side(&x); return x; }",
            "int f(void) { int x=1; return ((void)(x += 7), x); }",
            "void ping(void) {} int f(void) { (void)ping(); return 4; }",
            "struct S { int x; }; int f(void) { struct S s={3}; (void)s; return s.x; }",
            "int f(int *p) { (void)p; return 5; }",
        ] {
            let elf = compile_source(source)
                .unwrap_or_else(|why| panic!("{source}: {why}"));
            assert_eq!(&elf[..4], b"\x7fELF", "{source}");
        }
        assert!(compile_source("volatile int x; void f(void){(void)x;}").is_ok());
    }

    #[test]
    fn c99_volatile_scalar_objects() {
        for source in [
            "volatile int x; int f(void) { return x + x; }",
            "int f(volatile int *p) { return *p; }",
            "int f(void) { int *volatile p = 0; return p != 0; }",
            "volatile int x; void f(void) { x=1; x=2; ++x; x+=3; (void)x; }",
            "int f(volatile int x) { return x++; }",
            "int f(volatile int *p) { return (*p=1, *p+=2, ++*p); }",
            "int f(volatile int *p) { int a=(*p=1); int b=(*p+=2); return a+b; }",
            "int f(volatile double *p) { *p += 1.0; return *p != 0.0; }",
        ] {
            let elf = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&elf[..4], b"\x7fELF", "{source}");
        }
        for source in [
            "struct S { int x; }; volatile struct S s; int f(void) { return s.x; }",
            "struct S { volatile int x; int y; }; struct S s; int f(void) { s.x=2; return ++s.x+s.y; }",
            "union U {int x; double y;}; volatile union U u; int f(void){u.x=1; return u.x;}",
            "struct S {int a[2];}; volatile struct S s; int f(void){s.a[0]=2; return s.a[0];}",
            "struct S {int x;}; int f(volatile struct S *p){return p->x++;}",
            "struct S {volatile int *p;}; int f(void){int x=2; struct S s={&x}; return *s.p;}",
            "struct S {volatile int x; double y;}; int f(void){struct S s={1}; return s.x+s.y;}",
            "struct S {int x; float y;}; int f(void){volatile struct S s={.y=2}; return s.x+s.y;}",
        ] {
            let elf = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&elf[..4], b"\x7fELF");
        }
        for source in [
            "struct S {int x;}; volatile struct S s; void f(void){(void)s;}",
            "struct S {int x;}; volatile struct S s; void f(void){struct S t={1}; s=t;}",
            "struct S {volatile int x;}; int f(struct S s){return s.x;}",
        ] {
            let err = compile_source(source).expect_err("volatile aggregate remains unsupported");
            assert!(err.contains("volatile aggregate memory accesses"), "{source}: {err}");
        }
        for source in [
            "struct S {volatile unsigned x:3;}; struct S s; int f(void){return s.x;}",
            "struct S {unsigned x:3,y:5;}; volatile struct S s; int f(void){s.x=2; return ++s.x;}",
            "struct S {volatile signed x:5; unsigned y:4;}; struct S s; int f(void){s.x=-3; return s.x++;}",
            "struct S {volatile unsigned x:4; unsigned y:4;}; struct S s; int f(void){s.x+=2.0; return s.x;}",
        ] {
            let elf = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&elf[..4], b"\x7fELF");
        }
        for source in [
            "struct S {char c; volatile unsigned x:3;}; struct S s; int f(void){return ++s.x;}",
            "struct S {volatile unsigned x:3; char c;}; struct S s; int f(void){s.x=2; return s.x;}",
        ] {
            let elf = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&elf[..4], b"\x7fELF");
        }
        let plain = CType::Integer { rank: IntRank::Int, unsigned: false };
        let qualified = CType::Volatile(Box::new(plain.clone()));
        assert!(memory_flags(&qualified).volatile());
        assert!(!memory_flags(&CType::Pointer(Box::new(qualified))).volatile());
        assert!(!memory_flags(&plain).volatile());
    }

    #[test]
    fn volatile_array_elements() {
        for source in [
            "volatile int a[4]; int f(int i){ a[i]=42; return a[i]; }",
            "int f(void){ volatile int a[2]; a[0]=3; return ++a[0]; }",
            "int f(int i){ volatile int a[2][3]; a[i][1]=7; return a[i][1]; }",
        ] {
            let elf = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&elf[..4], b"\x7fELF");
        }
        for source in [
            "int f(void){ volatile int a[2]={1,2}; return a[0]; }",
            "int f(void){ volatile int a[8]={[3]=9}; return a[0]+a[3]+a[7]; }",
            "int f(void){ volatile int a[2][3]={[1][1]=5}; return a[1][1]; }",
            "int f(void){ volatile char a[5]=\"hi\"; return a[2]; }",
            "int f(void){ volatile double a[4]={2.0}; return a[3]!=0.0; }",
        ] {
            let elf = compile_source(source).unwrap_or_else(|e| panic!("{source}: {e}"));
            assert_eq!(&elf[..4], b"\x7fELF");
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn volatile_accesses_survive_codegen() {
        use std::{fs, process::Command};
        let dir = std::env::temp_dir().join(format!("mini-c-volatile-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let object = compile_source(concat!(
            "struct Bits {unsigned x:4,y:4;}; ",
            "int bit_update(volatile struct Bits *p){return ++p->x;} ",
            "struct Lead {char c; unsigned x:4,y:4;}; ",
            "struct Trail {unsigned x:4,y:4; char c;}; ",
            "int lead_update(volatile struct Lead *p){return ++p->x;} ",
            "int trail_update(volatile struct Trail *p){return ++p->x;} ",
            "void read_twice(volatile int *p){(void)*p; (void)*p;} ",
            "void write_twice(volatile int *p){*p=1; *p=2;} ",
            "int update(volatile int *p){int old=(*p)++; *p+=3; return old;} ",
            "volatile int a[2]; int array_update(void){a[1]=6; return ++a[1];} ",
            "int array_init(void){volatile int a[8]={[3]=9}; return a[0]+a[3]+a[7];} ",
            "int array_dense(void){volatile int a[2][3]={{1,2},{3}}; return a[0][1]+a[1][0]+a[1][2];} ",
            "int record_init(void){struct R {volatile int x; double y; int z;}; struct R r={.z=7,.x=2}; return r.x+r.y+r.z;}"
        )).unwrap();
        let path = dir.join("volatile.o");
        fs::write(&path, object).unwrap();
        // Inspect both otherwise-dead accesses. Ignore pointer spill/reload
        // traffic: the pointed-to objects are 32-bit, not pointer-sized.
        for name in ["read_twice", "write_twice", "bit_update"] {
            let output = Command::new("objdump").args(["-d", "-M", "intel"])
                .arg(format!("--disassemble={name}")).arg(&path).output().unwrap();
            assert!(output.status.success());
            let asm = String::from_utf8_lossy(&output.stdout);
            let accesses = asm.lines().filter(|line| line.contains("DWORD PTR [")
                && !line.contains("rsp") && !line.contains("rbp")).count();
            assert_eq!(accesses, 2, "{name}: {asm}");
        }
        for name in ["lead_update", "trail_update"] {
            let output = Command::new("objdump").args(["-d", "-M", "intel"])
                .arg(format!("--disassemble={name}")).arg(&path).output().unwrap();
            assert!(output.status.success());
            let asm = String::from_utf8_lossy(&output.stdout);
            let accesses: Vec<_> = asm.lines().filter(|line| line.contains(" PTR [")
                && !line.contains("rsp") && !line.contains("rbp")).collect();
            assert_eq!(accesses.len(), 2, "{name}: {asm}");
            assert!(accesses.iter().all(|line| line.contains("BYTE PTR [")
                || line.contains("WORD PTR [") && !line.contains("DWORD PTR [")
                    && !line.contains("QWORD PTR [")), "{name}: {asm}");
        }
        fs::write(dir.join("check.c"), r#"
struct Lead {char c; unsigned x:4,y:4;};
struct Trail {unsigned x:4,y:4; char c;};
extern int lead_update(volatile struct Lead *);
extern int trail_update(volatile struct Trail *);
struct Bits {unsigned x:4,y:4;};
extern int bit_update(volatile struct Bits *);
extern void read_twice(volatile int *);
extern void write_twice(volatile int *);
extern int update(volatile int *);
extern int array_update(void);
extern int array_init(void);
extern int array_dense(void);
extern int record_init(void);
int main(void) {
    volatile struct Lead lead = {91,7,11};
    volatile struct Trail trail = {7,11,92};
    if (lead_update(&lead) != 8 || lead.x != 8 || lead.y != 11 || lead.c != 91) return 3;
    if (trail_update(&trail) != 8 || trail.x != 8 || trail.y != 11 || trail.c != 92) return 4;
    volatile struct Bits bits = {7,11};
    if (bit_update(&bits) != 8 || bits.x != 8 || bits.y != 11) return 2;
    volatile int x = 9;
    read_twice(&x);
    write_twice(&x);
    if (x != 2 || update(&x) != 2 || x != 6) return 1;
    return array_update() != 7 || array_init() != 9 || array_dense() != 5 || record_init() != 9;
}
"#).unwrap();
        let link = Command::new("gcc").current_dir(&dir)
            .args(["volatile.o", "check.c", "-o", "check"]).output().unwrap();
        assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
        let status = Command::new(dir.join("check")).status().unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(status.success(), "volatile executable returned {status}");
    }

    #[test]
    fn emits_small_integer_aggregate_calls_and_returns() {
        let sources = [
            "struct Pair { long a; long b; }; \
             struct Pair make(long x,long y) { struct Pair p={x,y}; return p; } \
             long sum(struct Pair p) { return p.a*3+p.b; } \
             int main(void) { struct Pair p=make(5,11); return sum(p)!=26; }",
            "struct Tiny { char a; short b; }; \
             struct Tiny echo(struct Tiny x) { return x; } \
             int main(void) { struct Tiny t={7,23}; \
                 struct Tiny copy=echo(t); return copy.a!=7 || copy.b!=23; }",
            "struct Triple { int a,b,c; }; \
             struct Triple next(struct Triple x) { x.a+=1; x.c+=2; return x; } \
             int main(void) { struct Triple t={3,5,7}; t=next(t); \
                 return t.a!=4 || t.b!=5 || t.c!=9; }",
        ];
        for source in sources {
            let object = compile_source(source).unwrap_or_else(|e|
                panic!("integer aggregate ABI lowering failed: {source}: {e}"));
            assert_eq!(&object[..4], b"\x7fELF");
        }
    }

}

#[cfg(test)]
#[test]
fn static_compound_pointer_arithmetic_materializes_backing_objects() {
    for source in [
        "int *p=(int[]){1,2,3}+1; int main(void){return *p!=2;}",
        "struct S{int x;}; int *p=&((struct S[]){{1},{2}})[1].x; int main(void){return *p!=2;}",
        "int *p[2]={(int[]){1,2}+1,(int[]){3,4}+1}; int main(void){return *p[0]!=2||*p[1]!=4;}",
    ] {
        compile_source(source).unwrap_or_else(|error| panic!("{source}: {error}"));
    }
}

#[cfg(test)]
#[test]
fn builtin_unreachable_lowers_to_trap() {
    for source in [
        "void f(void){__builtin_unreachable();}",
        "int f(int x){ if (x) return x; __builtin_unreachable(); }",
        "int g(int x){ return x ? x : (__builtin_unreachable(), 0); }",
    ] {
        let object = compile_source(source).unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(&object[..4], b"\x7fELF");
    }
}

#[cfg(test)]
mod thunk_dedup_tests {
    use super::*;

    fn compile_main_clif(source: &str) -> (Compiler, String) {
        let mut parser = Parser::new(source);
        let mut checker = Checker::new(Target::default()).unwrap();
        let mut compiler = Compiler::new().unwrap();
        let mut function = None;
        while let Some(item) = parser.next_item().unwrap() {
            let checked = checker.check_item(item).unwrap();
            if let CheckedItem::Function(f) = checked {
                function = Some(f);
            } else {
                compiler.add(checked).unwrap();
            }
        }
        checker.finish_translation_unit().unwrap();
        let (_, ctx) = compiler.compile_function(function.unwrap()).unwrap();
        (compiler, ctx.func.to_string())
    }

    #[test]
    fn repeated_identical_variadic_calls_reuse_one_clif_wrapper_reference() {
        let source = concat!(
            "extern int log_event(int, ...); ",
            "int main(void) { log_event(1,2); log_event(1,2); log_event(1,2.5); ",
            "log_event(1,2.5); log_event(1,2); return 0; }");
        let (compiler, clif) = compile_main_clif(source);
        assert_eq!(compiler.vararg_thunks.entries.len(), 2, "{clif}");
        assert_eq!(compiler.vararg_thunks.by_key.len(), 2, "{clif}");
        let declarations: Vec<_> = clif.lines()
            .filter(|line| line.trim_start().starts_with("fn"))
            .collect();
        assert_eq!(declarations.len(), 2, "one CLIF wrapper per signature: {clif}");
        let targets: Vec<_> = clif.lines()
            .filter_map(|line| line.split("call ").nth(1))
            .filter_map(|rest| rest.split('(').next())
            .collect();
        assert_eq!(targets.len(), 5, "{clif}");
        assert_eq!(targets[0], targets[1], "{clif}");
        assert_eq!(targets[1], targets[4], "{clif}");
        assert_eq!(targets[2], targets[3], "{clif}");
        assert_ne!(targets[0], targets[2], "{clif}");
    }
}
