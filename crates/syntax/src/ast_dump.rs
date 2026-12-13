//! Unresolved syntax AST dump; byte spans refer to the parsed input.
use crate::ast::*;
use crate::stream::ExternalItem;
use crate::tree_text::{Quoted, TreeWriter};
use std::io::{self, Write};

macro_rules! line {
    ($w:expr, $($args:tt)*) => { $w.line(format_args!($($args)*)) };
}

pub fn dump_header<W: Write>(out: &mut W) -> io::Result<()> {
    writeln!(out, "ast 1 mini-c syntax")
}

pub fn dump_item<W: Write>(out: &mut W, item: &ExternalItem) -> io::Result<()> {
    let mut w = TreeWriter::new(out);
    match item {
        ExternalItem::Declaration(d) => decl(&mut w, "global", d),
        ExternalItem::Typedef(d) => decl(&mut w, "typedef", d),
        ExternalItem::Tag(t) => { line!(w, "tag-decl")?; w.children(|w| ty(w, t)) }
        ExternalItem::Function(f) => {
            line!(w, "function {} storage={} inline={} old-style={} @{}..{}", Quoted(&f.name), storage(f.storage), f.is_inline, f.old_style, f.span.lo, f.span.hi)?;
            w.children(|w| {
                attrs(w, f.symbol_attributes, f.name_span)?;
                line!(w, "result")?;
                w.children(|w| ty(w, &f.result))?;
                for p in &f.params { decl(w, "parameter", p)?; }
                stmt(w, &f.body)
            })
        }
    }
}

pub fn storage(s: StorageClass) -> &'static str {
    match s {
        StorageClass::Default => "default", StorageClass::Extern => "extern",
        StorageClass::Static => "static", StorageClass::Register => "register",
        StorageClass::ThreadLocal => "thread-local", StorageClass::ExternThreadLocal => "extern-thread-local",
        StorageClass::StaticThreadLocal => "static-thread-local",
    }
}
pub fn rank(r: FloatRank) -> &'static str {
    match r { FloatRank::Float => "float", FloatRank::Double => "double",
        FloatRank::LongDouble => "long-double", FloatRank::Float128 => "float128" }
}
pub fn tag_kind(k: TagKind) -> &'static str {
    match k { TagKind::Struct => "struct", TagKind::Union => "union", TagKind::Enum => "enum" }
}
pub fn binary(op: BinOp) -> &'static str {
    match op { BinOp::Add=>"add", BinOp::Sub=>"sub", BinOp::Mul=>"mul", BinOp::Div=>"div",
        BinOp::Mod=>"mod", BinOp::Eq=>"eq", BinOp::Ne=>"ne", BinOp::Lt=>"lt", BinOp::Le=>"le",
        BinOp::Gt=>"gt", BinOp::Ge=>"ge", BinOp::And=>"and", BinOp::Or=>"or",
        BinOp::BitAnd=>"bit-and", BinOp::BitOr=>"bit-or", BinOp::BitXor=>"bit-xor",
        BinOp::Shl=>"shl", BinOp::Shr=>"shr" }
}
pub fn unary(op: UnOp) -> &'static str {
    match op { UnOp::Plus=>"plus", UnOp::Neg=>"neg", UnOp::Not=>"not",
        UnOp::BitNot=>"bit-not", UnOp::Address=>"address", UnOp::Deref=>"deref" }
}
pub fn attrs<W: Write>(w: &mut TreeWriter<W>, a: SymbolAttributes, span: Option<Span>) -> io::Result<()> {
    if a.weak { line!(w, "weak")?; }
    if a.comdat { line!(w, "comdat")?; }
    if let Some(v)=a.visibility {
        line!(w, "visibility {}", match v { SymbolVisibility::Default=>"default", SymbolVisibility::Hidden=>"hidden", SymbolVisibility::Protected=>"protected" })?;
    }
    if let Some(s)=span { line!(w, "name-span @{}..{}", s.lo, s.hi)?; }
    Ok(())
}
fn decl<W: Write>(w: &mut TreeWriter<W>, kind: &str, d: &Decl) -> io::Result<()> {
    line!(w, "{} {} storage={} inline={} @{}..{}", kind, Quoted(&d.name), storage(d.storage), d.is_inline, d.span.lo, d.span.hi)?;
    w.children(|w| {
        attrs(w, d.symbol_attributes, d.name_span)?;
        if let Some(label)=&d.asm_label { line!(w, "asm-label {}", Quoted(label))?; }
        ty(w, &d.ty)?;
        if let Some(e)=&d.init { line!(w, "init")?; w.children(|w| expr(w,e))?; }
        Ok(())
    })
}
fn alignment<W: Write>(w: &mut TreeWriter<W>, a: &MemberAlignment) -> io::Result<()> {
    line!(w, "alignment")?;
    w.children(|w| match a { MemberAlignment::Constant(e)=>expr(w,e), MemberAlignment::AlignOf(t)=>ty(w,t) })
}
fn ty<W: Write>(w: &mut TreeWriter<W>, t: &Type) -> io::Result<()> {
    match t {
        Type::AutoType=>line!(w,"type auto"),
        Type::Void=>line!(w,"type void"), Type::Bool=>line!(w,"type bool"),
        Type::Char=>line!(w,"type char"), Type::Short=>line!(w,"type short"),
        Type::Int=>line!(w,"type int"), Type::Long=>line!(w,"type long"),
        Type::LongLong=>line!(w,"type long-long"), Type::BuiltinVaList=>line!(w,"type builtin-va-list"),
        Type::Floating(r)=>line!(w,"type {}",rank(*r)),
        Type::Alias(n)=>line!(w,"type alias {}",Quoted(n)),
        Type::TagRef(k,n)=>line!(w,"type tag-ref {} {}",tag_kind(*k),Quoted(n)),
        Type::TypeOfExpr(e)=>{line!(w,"type typeof-expr")?;w.children(|w|expr(w,e))}
        Type::TypeOfType(inner)|Type::Atomic(inner)|Type::Signed(inner)|Type::Unsigned(inner)|Type::Pointer(inner)|Type::UnprototypedFunction{result:inner}=>{
            let kind=match t {Type::TypeOfType(_)=>"typeof-type",Type::Atomic(_)=>"atomic",Type::Signed(_)=>"signed",Type::Unsigned(_)=>"unsigned",Type::Pointer(_)=>"pointer",_=>"unprototyped-function"};
            line!(w,"type {}",kind)?;w.children(|w|ty(w,inner))
        }
        Type::Qualified(t,q)=>{line!(w,"type qualified const={} volatile={} restrict={} atomic={}",q.is_const,q.is_volatile,q.is_restrict,q.is_atomic)?;w.children(|w|ty(w,t))}
        Type::Array(t,n)=>{line!(w,"type array")?;w.children(|w|{ty(w,t)?;if let Some(e)=n{expr(w,e)?;}Ok(())})}
        Type::BitField(t,n)=>{line!(w,"type bit-field")?;w.children(|w|{ty(w,t)?;expr(w,n)})}
        Type::MemberAligned(t,a)=>{line!(w,"type member-aligned")?;w.children(|w|{ty(w,t)?;alignment(w,a)})}
        Type::AggregateAligned(t,a)=>{line!(w,"type aggregate-aligned")?;w.children(|w|{ty(w,t)?;for a in a{alignment(w,a)?;}Ok(())})}
        Type::Struct{tag,members}|Type::Union{tag,members}=>{
            line!(w,"type {}",if matches!(t,Type::Struct{..}){"struct"}else{"union"})?;
            w.children(|w|{if let Some(n)=tag{line!(w,"tag {}",Quoted(n))?;}for d in members{decl(w,"member",d)?;}Ok(())})
        }
        Type::Enum{tag,enumerators}=>{line!(w,"type enum")?;w.children(|w|{if let Some(n)=tag{line!(w,"tag {}",Quoted(n))?;}for(n,e)in enumerators{line!(w,"enumerator {}",Quoted(n))?;if let Some(e)=e{w.children(|w|expr(w,e))?;}}Ok(())})}
        Type::Function{result,params}|Type::VariadicFunction{result,params}=>{
            line!(w,"type {}",if matches!(t,Type::Function{..}){"function"}else{"variadic-function"})?;
            w.children(|w|{line!(w,"result")?;w.children(|w|ty(w,result))?;for p in params{line!(w,"parameter-type")?;w.children(|w|ty(w,p))?;}Ok(())})
        }
    }
}
fn stmt<W: Write>(w: &mut TreeWriter<W>, s: &Stmt) -> io::Result<()> {
    match s {
        Stmt::Block(xs)=>{line!(w,"block")?;w.children(|w|{for s in xs{stmt(w,s)?;}Ok(())})}
        Stmt::Decl(d)=>decl(w,"decl",d), Stmt::Typedef(d)=>decl(w,"typedef",d),
        Stmt::Tag(t)=>{line!(w,"tag-decl")?;w.children(|w|ty(w,t))}
        Stmt::Expr(e)|Stmt::Return(e)=>{line!(w,"{}",if matches!(s,Stmt::Return(_)){"return"}else{"expr-stmt"})?;w.children(|w|{if let Some(e)=e{expr(w,e)?;}Ok(())})}
        Stmt::MustTailReturn(e)=>{line!(w,"musttail-return")?;w.children(|w|expr(w,e))}
        Stmt::BasicAsm{template,span}=>line!(w,"asm {} @{}..{}",Quoted(template),span.lo,span.hi),
        Stmt::ExtendedAsm{template,outputs,inputs,clobbers,span}=>{
            line!(w,"extended-asm {} @{}..{}",Quoted(template),span.lo,span.hi)?;
            w.children(|w|{for (kind,ops) in [("output",outputs),("input",inputs)] {for o in ops {
                line!(w,"{} constraint={} @{}..{}",kind,Quoted(&o.constraint),o.span.lo,o.span.hi)?;
                w.children(|w|{if let Some(n)=&o.name{line!(w,"name {}",Quoted(n))?;}expr(w,&o.expr)})?;
            }}for c in clobbers{line!(w,"clobber {}",Quoted(c))?;}Ok(())})
        }
        Stmt::If{cond,then,otherwise}=>{line!(w,"if")?;w.children(|w|{expr(w,cond)?;stmt(w,then)?;if let Some(s)=otherwise{line!(w,"else")?;w.children(|w|stmt(w,s))?;}Ok(())})}
        Stmt::While{cond,body}|Stmt::Switch{control:cond,body}|Stmt::DoWhile{cond,body}=>{
            line!(w,"{}",match s{Stmt::While{..}=>"while",Stmt::Switch{..}=>"switch",_=>"do-while"})?;
            w.children(|w|{expr(w,cond)?;stmt(w,body)})
        }
        Stmt::Case{value,high,body}=>{line!(w,"case")?;w.children(|w|{expr(w,value)?;if let Some(e)=high{line!(w,"high")?;w.children(|w|expr(w,e))?;}stmt(w,body)})}
        Stmt::Default(body)=>{line!(w,"default")?;w.children(|w|stmt(w,body))}
        Stmt::For{init,cond,step,body}=>{line!(w,"for")?;w.children(|w|{
            if let Some(s)=init{line!(w,"init")?;w.children(|w|stmt(w,s))?;}
            for (kind,e) in [("condition",cond),("step",step)]{if let Some(e)=e{line!(w,"{}",kind)?;w.children(|w|expr(w,e))?;}}
            stmt(w,body)
        })}
        Stmt::Break=>line!(w,"break"), Stmt::Continue=>line!(w,"continue"),
        Stmt::Label{name,span,body}=>{line!(w,"label {} @{}..{}",Quoted(name),span.lo,span.hi)?;w.children(|w|stmt(w,body))}
        Stmt::Goto{target,span}=>line!(w,"goto {} @{}..{}",Quoted(target),span.lo,span.hi),
    }
}
fn expr<W: Write>(w: &mut TreeWriter<W>, e: &Expr) -> io::Result<()> {
    match e {
        Expr::Located(e,s)=>{line!(w,"located @{}..{}",s.lo,s.hi)?;w.children(|w|expr(w,e))}
        Expr::Int(n)=>line!(w,"int {}",n),
        Expr::IntegerConstant(n)=>line!(w,"int {} nondecimal={} unsigned={} long={} long-long={}",n.value,n.nondecimal,n.unsigned,n.long,n.long_long),
        Expr::FloatLiteral(s,r)=>line!(w,"float {} {}",rank(*r),Quoted(s)),
        Expr::StringLiteral(bytes)=>{line!(w,"string-bytes")?;w.children(|w|{for b in bytes{line!(w,"byte {}",b)?;}Ok(())})}
        Expr::Name(n)=>line!(w,"ref {}",Quoted(n)),
        Expr::Initializer(xs)=>{line!(w,"initializer")?;w.children(|w|{for e in xs{expr(w,e)?;}Ok(())})}
        Expr::Designated{path,value}=>{line!(w,"designated")?;w.children(|w|{for d in path{match d{Designator::Field(n)=>line!(w,"field {}",Quoted(n))?,Designator::Index(e)=>{line!(w,"index")?;w.children(|w|expr(w,e))?;}}}expr(w,value)})}
        Expr::SizeofType(t)|Expr::AlignofType(t)=>{line!(w,"{}",if matches!(e,Expr::SizeofType(_)){"sizeof-type"}else{"alignof-type"})?;w.children(|w|ty(w,t))}
        Expr::SizeofExpr(x)|Expr::IsoArrayBound(x)=>{line!(w,"{}",if matches!(e,Expr::SizeofExpr(_)){"sizeof-expr"}else{"iso-array-bound"})?;w.children(|w|expr(w,x))}
        Expr::Unary(op,x)=>{line!(w,"unary {}",unary(*op))?;w.children(|w|expr(w,x))}
        Expr::Binary(op,a,b)|Expr::CompoundAssign(op,a,b)=>{line!(w,"{} {}",if matches!(e,Expr::Binary(..)){"binary"}else{"compound-assign"},binary(*op))?;w.children(|w|{expr(w,a)?;expr(w,b)})}
        Expr::Index(a,b)|Expr::Assign(a,b)|Expr::Comma(a,b)=>{line!(w,"{}",match e{Expr::Index(..)=>"index",Expr::Assign(..)=>"assign",_=>"comma"})?;w.children(|w|{expr(w,a)?;expr(w,b)})}
        Expr::Call(f,args)=>{line!(w,"call")?;w.children(|w|{expr(w,f)?;for a in args{expr(w,a)?;}Ok(())})}
        Expr::Member(x,n,arrow)=>{line!(w,"member {} arrow={}",Quoted(n),arrow)?;w.children(|w|expr(w,x))}
        Expr::StatementExpression(xs)=>{line!(w,"statement-expression")?;w.children(|w|{for s in xs{stmt(w,s)?;}Ok(())})}
        Expr::CompoundLiteral(t,x)|Expr::Cast(t,x)=>{line!(w,"{}",if matches!(e,Expr::Cast(..)){"cast"}else{"compound-literal"})?;w.children(|w|{ty(w,t)?;expr(w,x)})}
        Expr::Conditional(c,a,b)=>{line!(w,"conditional")?;w.children(|w|{expr(w,c)?;expr(w,a)?;expr(w,b)})}
        Expr::Update{target,increment,postfix}=>{line!(w,"update increment={} postfix={}",increment,postfix)?;w.children(|w|expr(w,target))}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Parser,GnuExtensions};
    use crate::stream::ItemSource;
    #[test]
    fn switch_tree_is_readable_and_deterministic() {
        let mut parser=Parser::new_with_spans("int f(int x) { switch(x) { case 1 ... 5: return 7; default: return 0; } }").with_gnu_extensions(GnuExtensions::Enabled);
        let item=parser.next_item().unwrap().unwrap();
        let mut a=Vec::new(); let mut b=Vec::new();
        for out in [&mut a,&mut b] {dump_header(out).unwrap();dump_item(out,&item).unwrap();}
        assert_eq!(a,b);
        let text=String::from_utf8(a).unwrap();
        for expected in ["ast 1 mini-c syntax\n","function \"f\"","switch\n","case\n","high\n","int 5\n","default\n"] {assert!(text.contains(expected),"{text}");}
    }
}
