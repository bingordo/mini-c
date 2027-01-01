//! P11 parser regressions: comma-delimited GNU output operands are syntax,
//! independent of target-owned machine and ABI admission policies.

use mini_c_syntax::{parser::Parser,stream::{ItemSource,ExternalItem},ast::Stmt};

#[test]
fn parses_named_mixed_gp_memory_outputs_in_both_orders() {
    for (src,first,second) in [
        (r#"int f(int *p,int x){int y;asm volatile("movl %[in],%[mem]; movl %[mem],%[out]":[out]"=&r"(y),[mem]"=m"(*p):[in]"r"(x):"cc","memory");return y;}"#,"out","mem"),
        (r#"int f(int *p,int x){int y;asm volatile("addl %[in],%[mem];movl %[mem],%[out]":[mem]"+m"(*p),[out]"=r"(y):[in]"r"(x):"cc");return y;}"#,"mem","out"),
    ] {
        let Some(ExternalItem::Function(function))=Parser::new(src).next_item().unwrap()
        else {panic!("expected a C function")};
        let Stmt::Block(stmts)=function.body else {panic!("expected function body")};
        let Some(Stmt::ExtendedAsm{outputs,inputs,template,..})=
            stmts.iter().find(|item|matches!(item,Stmt::ExtendedAsm{..}))
        else {panic!("expected extended asm")};
        assert_eq!(outputs.len(),2);
        assert_eq!(outputs[0].name.as_deref(),Some(first));
        assert_eq!(outputs[1].name.as_deref(),Some(second));
        assert_eq!(inputs.len(),1);
        assert_eq!(inputs[0].name.as_deref(),Some("in"));
        assert!(template.contains("%[mem]"));
    }
}

#[test]
fn rejects_malformed_mixed_output_delimiters() {
    for src in [
        r#"int f(void){int x,y;asm("nop":"=r"(x),:"r"(y));}"#,
        r#"int f(void){int x,y;asm("nop":"=r"(x),,: "r"(y));}"#,
        r#"int f(void){int x,y;asm("nop":"=r"(x),"=m"(y),:"r"(x));}"#,
        r#"int f(void){int x,y;asm("nop":"=r"(x) "m"(y):"r"(x));}"#,
    ] {
        assert!(Parser::new(src).next_item().is_err(),
            "malformed GNU asm output delimiter accepted: {src}");
    }
}

#[test]
fn parses_more_than_two_input_operands_for_sema_validation() {
    let src = r#"void f(unsigned short *c, unsigned char *a, unsigned char *b, unsigned char *d, unsigned short *sw, unsigned short *cw){__asm__ __volatile__(".intel_syntax noprefix; fldcw word ptr [%0]; fld tbyte ptr [%1]; fld tbyte ptr [%2]; faddp st(1), st(0); fstp tbyte ptr [%3]; fnstsw word ptr [%4]; fldcw word ptr [%5]; .att_syntax;" : : "r"(c), "r"(a), "r"(b), "r"(d), "r"(sw), "r"(cw) : "memory");}"#;
    let Some(ExternalItem::Function(function)) = Parser::new(src).next_item().unwrap()
    else { panic!("expected a C function") };
    let Stmt::Block(stmts) = function.body else { panic!("expected function body") };
    let Some(Stmt::ExtendedAsm { outputs, inputs, clobbers, .. }) =
        stmts.iter().find(|item| matches!(item, Stmt::ExtendedAsm { .. }))
    else { panic!("expected extended asm") };
    assert!(outputs.is_empty());
    assert_eq!(inputs.len(), 6);
    assert!(inputs.iter().all(|operand| operand.constraint == "r"));
    assert_eq!(clobbers, &["memory"]);
}

#[test]
fn parses_three_outputs_and_preserves_signed_input_constraint_verbatim() {
    let src = r#"int f(int v){int a,b,c;__asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+0"(v));return a+b+c;}"#;
    let Some(ExternalItem::Function(function)) = Parser::new(src).next_item().unwrap()
    else { panic!("expected a C function") };
    let Stmt::Block(stmts) = function.body else { panic!("expected function body") };
    let Some(Stmt::ExtendedAsm { outputs, inputs, clobbers, .. }) =
        stmts.iter().find(|item| matches!(item, Stmt::ExtendedAsm { .. }))
    else { panic!("expected extended asm") };
    assert_eq!(outputs.len(), 3);
    assert!(outputs.iter().all(|operand| operand.constraint == "=r"));
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].constraint, "+0");
    assert!(clobbers.is_empty());
}

#[test]
fn rejects_malformed_input_delimiters() {
    for src in [
        r#"void f(int a,int b,int c){__asm__("nop"::"r"(a),"r"(b),:"memory");}"#,
        r#"void f(int a,int b,int c){__asm__("nop"::"r"(a),"r"(b),,"r"(c));}"#,
        r#"void f(int a,int b){__asm__("nop"::"r"(a) "r"(b));}"#,
    ] {
        assert!(Parser::new(src).next_item().is_err(),
            "malformed GNU asm input delimiter accepted: {src}");
    }
}

