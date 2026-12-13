//! Streaming dump of the existing checked tree, before IR lowering.
use crate::{CheckedItem, CheckedDecl, CheckedStmt, CheckedExpr, CheckedExprKind, CType, IntRank, Category, Linkage};
use mini_c_syntax::{ast_dump::{storage, rank, tag_kind, binary, unary, attrs}, tree_text::{Quoted,TreeWriter}};
use std::io::{self,Write};
macro_rules! line { ($w:expr,$($args:tt)*) => {$w.line(format_args!($($args)*))}; }
pub fn dump_header(out:&mut impl Write)->io::Result<()> { writeln!(out,"ast 1 mini-c checked") }
fn linkage(l:Linkage)->&'static str {match l{Linkage::None=>"none",Linkage::Internal=>"internal",Linkage::External=>"external"}}
fn int_rank(r:IntRank)->&'static str {match r{IntRank::Bool=>"bool",IntRank::Char=>"char",IntRank::Short=>"short",IntRank::Int=>"int",IntRank::Long=>"long",IntRank::LongLong=>"long-long"}}
pub fn dump_item<W:Write>(out:&mut W,item:&CheckedItem)->io::Result<()> {
    let mut w=TreeWriter::new(out);
    match item {
        CheckedItem::Declaration(d)=>decl(&mut w,"global",d),
        CheckedItem::Tag=>line!(w,"tag-decl"),
        CheckedItem::Typedef{name,ty:t}=>{line!(w,"typedef {}",Quoted(name))?;w.children(|w|ty(w,t))}
        CheckedItem::Function(f)=>{
            line!(w,"function {} linkage={} inline-only={} @{}..{}",Quoted(&f.name),linkage(f.linkage),f.inline_only_candidate,f.span.lo,f.span.hi)?;
            w.children(|w|{attrs(w,f.symbol_attributes,None)?;ty(w,&f.signature)?;for p in &f.params{decl(w,"parameter",p)?;}stmt(w,&f.body)})
        }
    }
}
fn ty<W:Write>(w:&mut TreeWriter<W>,t:&CType)->io::Result<()> {
    match t {
        CType::Void=>line!(w,"type void"),
        CType::Integer{rank:r,unsigned}=>line!(w,"type {} unsigned={}",int_rank(*r),unsigned),
        CType::Floating(r)=>line!(w,"type {}",rank(*r)),
        CType::TagRef{kind,name,identity}=>line!(w,"type tag-ref {} {} id={}",tag_kind(*kind),Quoted(name),identity),
        CType::Struct{identity,tag,members,size,align}|CType::Union{identity,tag,members,size,align}=>{
            line!(w,"type {} id={} size={} align={}",if matches!(t,CType::Struct{..}){"struct"}else{"union"},identity,size,align)?;
            w.children(|w|{if let Some(n)=tag{line!(w,"tag {}",Quoted(n))?;}for m in members{
                line!(w,"member {} offset={}",Quoted(&m.name),m.offset)?;
                w.children(|w|{if let Some(b)=m.bit_field{line!(w,"bit-field shift={} width={}",b.shift,b.width)?;}ty(w,&m.ty)})?;
            }Ok(())})
        }
        CType::Qualified(i)|CType::Volatile(i)|CType::Atomic(i)|CType::Pointer(i)|CType::UnprototypedFunction{result:i}=>{
            line!(w,"type {}",match t{CType::Qualified(_)=>"const",CType::Volatile(_)=>"volatile",CType::Atomic(_)=>"atomic",CType::Pointer(_)=>"pointer",_=>"unprototyped-function"})?;
            w.children(|w|ty(w,i))
        }
        CType::Array(i,n)=>{if let Some(n)=n{line!(w,"type array count={}",n)?;}else{line!(w,"type array incomplete")?;}w.children(|w|ty(w,i))}
        CType::VariableArray(i,id)=>{line!(w,"type variable-array extent={}",id)?;w.children(|w|ty(w,i))}
        CType::Function{result,params}|CType::VariadicFunction{result,params}=>{
            line!(w,"type {}",if matches!(t,CType::Function{..}){"function"}else{"variadic-function"})?;
            w.children(|w|{line!(w,"result")?;w.children(|w|ty(w,result))?;for p in params{line!(w,"parameter-type")?;w.children(|w|ty(w,p))?;}Ok(())})
        }
    }
}
fn bounds<W:Write>(w:&mut TreeWriter<W>,b:&crate::RuntimeBounds)->io::Result<()> {
    for (id,e) in b.iter(){line!(w,"extent {}",id)?;w.children(|w|expr(w,e))?;}Ok(())
}
fn decl<W:Write>(w:&mut TreeWriter<W>,kind:&str,d:&CheckedDecl)->io::Result<()> {
    line!(w,"{} {} storage={} linkage={} inline={} @{}..{}",kind,Quoted(&d.name),storage(d.storage),linkage(d.linkage),d.is_inline,d.span.lo,d.span.hi)?;
    w.children(|w|{attrs(w,d.symbol_attributes,None)?;ty(w,&d.ty)?;bounds(w,&d.runtime_bounds)?;
        if let Some(n)=&d.asm_label{line!(w,"asm-label {}",Quoted(n))?;}
        if let Some(e)=&d.initializer{line!(w,"init")?;w.children(|w|expr(w,e))?;}Ok(())})
}
fn stmt<W:Write>(w:&mut TreeWriter<W>,s:&CheckedStmt)->io::Result<()> {
    use CheckedStmt as S;
    match s {
        S::Block(xs)=>{line!(w,"block")?;w.children(|w|{for s in xs{stmt(w,s)?;}Ok(())})}
        S::Decl(d)=>decl(w,"decl",d),
        S::Typedef{name,ty:t,runtime_bounds}=>{line!(w,"typedef {}",Quoted(name))?;w.children(|w|{ty(w,t)?;bounds(w,runtime_bounds)})}
        S::Tag=>line!(w,"tag-decl"),
        S::Expr(e)|S::Return(e)=>{line!(w,"{}",if matches!(s,S::Return(_)){"return"}else{"expr-stmt"})?;w.children(|w|{if let Some(e)=e{expr(w,e)?;}Ok(())})}
        S::MustTailReturn(e)=>{line!(w,"musttail-return")?;w.children(|w|expr(w,e))}
        S::BasicAsm{template,span}=>line!(w,"asm {} @{}..{}",Quoted(template),span.lo,span.hi),
        S::ExtendedAsm{template,outputs,inputs,clobbers,span}=>{
            line!(w,"extended-asm {} @{}..{}",Quoted(template),span.lo,span.hi)?;
            w.children(|w|{for(kind,ops)in [("output",outputs),("input",inputs)]{for o in ops{line!(w,"{} constraint={}",kind,Quoted(&o.constraint))?;w.children(|w|expr(w,&o.expr))?;}}for c in clobbers{line!(w,"clobber {}",Quoted(c))?;}Ok(())})
        }
        S::If{cond,then,otherwise}=>{line!(w,"if")?;w.children(|w|{expr(w,cond)?;stmt(w,then)?;if let Some(s)=otherwise{line!(w,"else")?;w.children(|w|stmt(w,s))?;}Ok(())})}
        S::While{cond,body}|S::Switch{control:cond,body}|S::DoWhile{cond,body}=>{
            line!(w,"{}",match s{S::While{..}=>"while",S::Switch{..}=>"switch",_=>"do-while"})?;
            w.children(|w|{expr(w,cond)?;stmt(w,body)})
        }
        S::Case{value,high,body}=>{line!(w,"case {}..={}",value,high)?;w.children(|w|stmt(w,body))}
        S::Default(body)=>{line!(w,"default")?;w.children(|w|stmt(w,body))}
        S::For(f)=>{line!(w,"for")?;w.children(|w|{if let Some(s)=&f.init{line!(w,"init")?;w.children(|w|stmt(w,s))?;}for(k,e)in [("condition",&f.cond),("step",&f.step)]{if let Some(e)=e{line!(w,"{}",k)?;w.children(|w|expr(w,e))?;}}stmt(w,&f.body)})}
        S::Break=>line!(w,"break"),S::Continue=>line!(w,"continue"),
        S::Label{name,body}=>{line!(w,"label {}",Quoted(name))?;w.children(|w|stmt(w,body))}
        S::Goto{target}=>line!(w,"goto {}",Quoted(target)),
    }
}
fn expr<W:Write>(w:&mut TreeWriter<W>,e:&CheckedExpr)->io::Result<()> {
    let cat=match e.category{Category::Value=>"value",Category::LValue=>"lvalue",Category::Function=>"function"};
    if let Some(s)=e.source_span{line!(w,"expr {} @{}..{}",cat,s.lo,s.hi)?;}else{line!(w,"expr {}",cat)?;}
    w.children(|w|{ty(w,&e.ty)?;kind(w,&e.kind)})
}
fn kind<W:Write>(w:&mut TreeWriter<W>,k:&CheckedExprKind)->io::Result<()> {
    use CheckedExprKind as K;
    match k {
        K::Literal(v)=>line!(w,"int {}",v),K::EnumConstant(v)=>line!(w,"enum-constant {}",v),
        K::FloatLiteral(v)=>line!(w,"float {}",Quoted(v)),K::Name(n)=>line!(w,"ref {}",Quoted(n)),
        K::StringLiteral(bs)=>{line!(w,"string-bytes")?;w.children(|w|{for b in bs{line!(w,"byte {}",b)?;}Ok(())})}
        K::Initializer(xs)=>{line!(w,"initializer")?;w.children(|w|{for e in xs{expr(w,e)?;}Ok(())})}
        K::SparseInitializer(xs)=>{line!(w,"sparse-initializer")?;w.children(|w|{for(i,e)in xs{line!(w,"index {}",i)?;w.children(|w|expr(w,e))?;}Ok(())})}
        K::DeepInitializer(xs)=>{line!(w,"deep-initializer")?;w.children(|w|{for(p,e)in xs{line!(w,"path")?;w.children(|w|{for i in p{line!(w,"index {}",i)?;}expr(w,e)})?;}Ok(())})}
        K::StaticCompoundLiteral{symbol,initializer}=>{line!(w,"static-compound-literal {}",Quoted(symbol))?;w.children(|w|expr(w,initializer))}
        K::CompoundLiteral(x)|K::BuiltinCtz(x)|K::BuiltinIsNan(x)|K::BuiltinIsInfSign(x)|K::Convert(x)|K::Load(x)|K::ArrayDecay(x)=>{
            line!(w,"{}",match k{K::CompoundLiteral(_)=>"compound-literal",K::BuiltinCtz(_)=>"ctz",K::BuiltinIsNan(_)=>"isnan",K::BuiltinIsInfSign(_)=>"isinf-sign",K::Convert(_)=>"convert",K::Load(_)=>"load",_=>"array-decay"})?;w.children(|w|expr(w,x))
        }
        K::Unary(op,x)=>{line!(w,"unary {}",unary(*op))?;w.children(|w|expr(w,x))}
        K::Binary(op,a,b)=>{line!(w,"binary {}",binary(*op))?;w.children(|w|{expr(w,a)?;expr(w,b)})}
        K::Comma(a,b)|K::Assign(a,b)=>{line!(w,"{}",if matches!(k,K::Comma(..)){"comma"}else{"assign"})?;w.children(|w|{expr(w,a)?;expr(w,b)})}
        K::Conditional(c,a,b)=>{line!(w,"conditional")?;w.children(|w|{expr(w,c)?;expr(w,a)?;expr(w,b)})}
        K::CompoundAssign(op,a,b,t)=>{line!(w,"compound-assign {}",binary(*op))?;w.children(|w|{ty(w,t)?;expr(w,a)?;expr(w,b)})}
        K::Update{target,increment,postfix,computation_ty}=>{line!(w,"update increment={} postfix={}",increment,postfix)?;w.children(|w|{ty(w,computation_ty)?;expr(w,target)})}
        K::Call(f,args)=>{line!(w,"call")?;w.children(|w|{expr(w,f)?;for a in args{expr(w,a)?;}Ok(())})}
        K::StatementExpression{statements,result}=>{line!(w,"statement-expression")?;w.children(|w|{for s in statements{stmt(w,s)?;}if let Some(e)=result{line!(w,"result")?;w.children(|w|expr(w,e))?;}Ok(())})}
        K::BuiltinBitCount(b,x)=>{line!(w,"bit-count {}",match b{crate::builtins::BitCountKind::LeadingZero=>"leading-zero",crate::builtins::BitCountKind::TrailingZero=>"trailing-zero",crate::builtins::BitCountKind::Population=>"population"})?;w.children(|w|expr(w,x))}
        K::BuiltinByteSwap(n,x)=>{line!(w,"byte-swap {}",n)?;w.children(|w|expr(w,x))}
        K::BuiltinAtomic(a)=>{
            use crate::builtins::BuiltinId as B;
            let name=match a.builtin{B::AtomicLoadN=>"load",B::AtomicStoreN=>"store",B::AtomicExchangeN=>"exchange",B::AtomicFetchAdd=>"fetch-add",B::AtomicFetchSub=>"fetch-sub",B::AtomicFetchAnd=>"fetch-and",B::AtomicFetchOr=>"fetch-or",B::AtomicFetchXor=>"fetch-xor",B::AtomicCompareExchangeN=>"compare-exchange",B::AtomicThreadFence=>"thread-fence",B::AtomicSignalFence=>"signal-fence",B::AtomicIsLockFree=>"is-lock-free",_=>return Err(io::Error::new(io::ErrorKind::InvalidData,"non-atomic builtin in atomic node"))};
            line!(w,"atomic {} bytes={} alignment={} order={} weak={}",name,a.bytes,a.alignment,a.success_order,a.weak)?;
            w.children(|w|{if let Some(o)=a.failure_order{line!(w,"failure-order {}",o)?;}for e in &a.operands{expr(w,e)?;}Ok(())})
        }
        K::Member(x,o)=>{line!(w,"member offset={}",o)?;w.children(|w|expr(w,x))}
        K::BitFieldMember(x,o,s,n)=>{line!(w,"bit-field-member offset={} shift={} width={}",o,s,n)?;w.children(|w|expr(w,x))}
    }
}
