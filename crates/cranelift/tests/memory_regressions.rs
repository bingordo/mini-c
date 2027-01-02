//! Executable-object compilation smoke tests for the next C memory milestone.
//! Global object tests exercise data emission and relocations.
use mini_c_cranelift::compile_source;
use std::{fs, process::Command};

fn emits_elf(src: &str) {
    let obj = compile_source(src).unwrap_or_else(|e| panic!("failed to compile {src:?}: {e}"));
    assert!(obj.len() > 64);
    assert_eq!(&obj[..4], b"\x7fELF");
}

#[test]
fn explicit_pointer_to_uintptr_casts_compile_for_lp64() {
    emits_elf("typedef unsigned long uintptr_t; \
        uintptr_t addr(char *p) { return (uintptr_t)p; } \
        int main(void) { char s[8]; return ((uintptr_t)s & 7) == 0; }");
}

#[test]
fn c99_switch_direct_labels_fallthrough_and_default_emit_elf() {
    emits_elf(
        "int choose(int x) { int total=0; switch(x) { \
         case 1: total=3; break; \
         case 2: total=4; case 3: total+=5; break; \
         default: total=6; } return total; } \
         int main(void) { return choose(1)!=3 || choose(2)!=9 || \
         choose(3)!=5 || choose(99)!=6; }"
    );
}

#[test]
fn c99_switch_nested_loop_break_continue_and_unsigned_cases_emit_elf() {
    emits_elf(
        "int main(void) { unsigned long x=~0UL; int result=0; \
         switch(x) { case 18446744073709551615UL: result=2; break; default: result=7; } \
         for(int i=0;i<4;i++){switch(i){case 1: continue; default: result+=i;} result+=3;} \
         return result != 16; }"
    );
    emits_elf(
        "int main(void) { int value=0; switch(1) { \
         case 1: switch(2) { case 2: value=7; break; default: value=9; } \
         value+=3; break; default: value=11; } return value!=10; }"
    );
}

#[test]
fn c99_switch_nested_case_and_skipped_local_emit_elf() {
    emits_elf(
        "int f(int x){switch(x){if(x){case 1: return 1;} default: return 0;}}"
    );
    // A selected case can bypass the initializer. Assign before reading the
    // local to keep the executed C program defined.
    emits_elf(
        "int f(int x){switch(x){int y=3; case 1: y=7; return y; default: return 0;}}"
    );
    emits_elf(concat!(
        "int f(int x){switch(x){for(int i=0;i<3;i++){case 1: i=2; break;} ",
        "break; default: return 0;}return 3;}"
    ));
}

#[test]
fn c99_switch_goto_arm_labels_emit_elf() {
    emits_elf(
        "int f(int x){goto done;switch(x){case 1: done: return 1;default:return 0;}}"
    );
    emits_elf(
        "int f(int x){goto done;switch(x){int y=8; done: y=3; break;}return 3;}"
    );
    emits_elf(
        "int f(int x){goto done;switch(x){case 1: if(x){done: return 9;} break;}return 0;}"
    );
}

#[test]
fn c99_bool_pointer_scalar_conversions_compile() {
    emits_elf("int nonnull(_Bool b) { return b; } \
        _Bool is_nonnull(int *p) { return p; } \
        int main(void) { int x=0; int *p=&x; \
          _Bool a=p, b=(_Bool)p, c=(int*)0, d=0; \
          d=p; return nonnull(p) && is_nonnull(p) && a && b && d && !c ? 0 : 1; }");
}

#[test]
fn c99_sizeof_named_aggregate_type_name_emits_elf() {
    emits_elf("struct Flags { _Bool first; int middle; _Bool last; }; \
        int main(void) { return sizeof(struct Flags)==12 ? 0 : 1; }");
}

#[test]
fn c99_bool_struct_fields_and_arrays_compile() {
    emits_elf("struct Flags { _Bool active; int count; _Bool ready; }; \
        int main(void) { struct Flags f; _Bool flags[3]; \
        f.active=256; f.count=17; f.ready=0; \
        flags[0]=0; flags[1]=256; flags[2]=3; \
        return sizeof(f)!=12 || sizeof(flags)!=3 || \
            f.active!=1 || f.count!=17 || f.ready!=0 || \
            flags[0]!=0 || flags[1]!=1 || flags[2]!=1; }");
}

#[test]
fn c99_bool_truth_conversion_and_promotion_compile() {
    emits_elf("_Bool g = 256; int main(void) { _Bool x = 2; \
        _Bool y = 256; return x == 1 && y == 1 && g == 1 ? 0 : 1; }");
}

#[test]
fn pointer_aliasing_and_array_indexing_compile() {
    emits_elf("int main(void) { int a[4]; int *p=a; p[1]=11; a[2]=7; return a[1]+p[2]-18; }");
}

#[test]
fn nested_arrays_and_pointer_parameter_compile() {
    emits_elf("int put(int *p,int i) { p[i]=19; return p[i]; } int main(void) { int a[2][3]; return put(a[1],2)-19; }");
}

#[test]
fn local_address_taken_across_direct_call_compiles() {
    emits_elf("int change(int *p) { *p=17; return 0; } int main(void) { int x=3; change(&x); return x-17; }");
}

#[test]
fn rejects_incomplete_local_array() {
    let err=compile_source("int main(void) { int a[]; return 0; }").unwrap_err();
    assert!(err.contains("incomplete"), "{err}");
}

#[test]
fn initialized_global_object_compiles() {
    emits_elf("int g=7; int main(void) { return g-7; }");
}

#[test]
fn internal_global_and_extern_reference_compile() {
    emits_elf("static int g=9; extern int g; int main(void) { return g-9; }");
}

#[test]
fn mutable_global_object_compiles() {
    emits_elf("int counter=10; int increment(void) { counter=counter+1; return counter; } int main(void) { return increment()-11; }");
}

#[test]
fn tentative_global_zero_initialization_compiles() {
    emits_elf("int counter; int main(void) { return counter; }");
}

#[test]
fn global_pointer_initializer_emits_relocation() {
    emits_elf("int g; int *p=&g; int main(void) { return *p; }");
}

#[test]
fn unresolved_extern_global_emits_relocatable_object() {
    emits_elf("extern int shared; int get(void) { return shared; }");
}

#[test]
fn extern_declaration_then_definition_compiles() {
    emits_elf("extern int shared; int shared=42; int main(void) { return shared-42; }");
}

#[test]
fn repeated_tentative_definitions_compile() {
    emits_elf("int shared; int shared; int main(void) { shared=5; return shared-5; }");
}

#[test]
fn local_variable_shadows_global_object() {
    emits_elf("int x=13; int main(void) { int x=7; return x-7; }");
}

#[test]
fn null_pointer_global_initializer_compiles() {
    emits_elf("int *p=0; int main(void) { return p==0; }");
}

#[test]
fn pointer_global_tentative_definition_compiles() {
    emits_elf("int *p; int main(void) { return p==0; }");
}

#[test]
fn global_pointer_to_named_global_emits_relocation() {
    emits_elf("int value=37; int *ptr=&value; int main(void) { return *ptr-37; }");
}

#[test]
fn global_pointer_to_extern_emits_relocation() {
    emits_elf("extern int value; int *ptr=&value; int main(void) { return *ptr; }");
}

#[test]
fn global_array_decay_pointer_initializer_emits_relocation() {
    emits_elf("int values[3]; int *p=values; int main(void) { p[1]=7; return values[1]-7; }");
}

#[test]
fn extern_array_decay_pointer_initializer_emits_relocation() {
    emits_elf("extern int values[3]; int *p=values; int main(void) { return p[1]; }");
}


#[test]
fn local_string_pointer_and_character_index_compile() {
    emits_elf(r#"int main(void) { char *p="hello"; return p[1]-'e'; }"#);
}

#[test]
fn string_literal_as_function_argument_compiles() {
    emits_elf(r#"int second(char *p) { return p[1]; } int main(void) { return second("abc")-'b'; }"#);
}

#[test]
fn global_string_pointer_initializer_emits_relocation() {
    emits_elf(r#"char *p="hello"; int main(void) { return p[4]-'o'; }"#);
}

#[test]
fn string_literal_escape_bytes_and_embedded_nul_compile() {
    emits_elf(r#"int main(void) { char *p="a\n\x42\0z"; return p[1]+p[2]+p[3]-76; }"#);
}

#[test]
fn global_character_array_from_string_emits_elf() {
    emits_elf(r#"char text[4]="abc"; int main(void) { return text[2]-'c'; }"#);
    emits_elf(r#"char inferred[]="abc"; int main(void) { return inferred[3]; }"#);
    emits_elf(r#"unsigned char padded[8]="hi"; int main(void) { return padded[7]; }"#);
    emits_elf(r#"char exact[3]="abc"; int main(void) { return exact[2]-'c'; }"#);
}

#[test]
fn local_character_array_from_string_emits_elf() {
    emits_elf(r#"int main(void) { char text[]="abc"; return text[3]; }"#);
    emits_elf(r#"int main(void) { char short_string[3]="abc"; return short_string[2]-'c'; }"#);
    emits_elf(r#"int main(void) { char padded[13]="ok"; return padded[12]; }"#);
    emits_elf(r#"int main(void) { unsigned char bytes[4]="\377"; return bytes[0]-255; }"#);
}

#[test]
fn local_character_array_string_data_and_volatile_tail_match_expected_bytes() {
    let source = r#"
        static int verify_x_fill(const char *bytes, unsigned long count) {
            if (bytes[0] != 'x') return 1;
            for (unsigned long i = 1; i < count; ++i) {
                if (bytes[i] != 0) return 1;
            }
            return 0;
        }
        int main(void) {
            char a3[3] = "x";
            char a256[256] = "x";
            char a257[257] = "x";
            char a4096[4096] = "x";
            char exact_nul[4] = "abc";
            char exact_no_nul[3] = "abc";
            char embedded[8] = "a\0b";
            char empty[4] = "";
            volatile char volatile4096[4096] = "x";
            struct S { char a[8]; char b[8]; };
            struct S s = { .a = "hi", .a[5] = 'x', .b = "ok" };
            if (sizeof(a3) != 3 || sizeof(a256) != 256 ||
                sizeof(a257) != 257 || sizeof(a4096) != 4096) return 1;
            if (verify_x_fill(a3, 3) || verify_x_fill(a256, 256) ||
                verify_x_fill(a257, 257) || verify_x_fill(a4096, 4096)) return 2;
            if (exact_nul[0] != 'a' || exact_nul[1] != 'b' ||
                exact_nul[2] != 'c' || exact_nul[3] != 0) return 3;
            if (exact_no_nul[0] != 'a' || exact_no_nul[1] != 'b' ||
                exact_no_nul[2] != 'c') return 4;
            if (embedded[0] != 'a' || embedded[1] != 0 || embedded[2] != 'b' ||
                embedded[3] != 0 || embedded[7] != 0) return 5;
            if (empty[0] != 0 || empty[3] != 0) return 6;
            if (s.a[0] != 'h' || s.a[1] != 'i' || s.a[2] != 0 ||
                s.a[3] != 0 || s.a[4] != 0 || s.a[5] != 'x' ||
                s.a[6] != 0 || s.a[7] != 0) return 7;
            if (s.b[0] != 'o' || s.b[1] != 'k' || s.b[2] != 0 ||
                s.b[3] != 0 || s.b[4] != 0 || s.b[5] != 0 ||
                s.b[6] != 0 || s.b[7] != 0) return 8;
            if (volatile4096[0] != 'x') return 9;
            for (unsigned long i = 1; i < 4096; ++i) {
                if (volatile4096[i] != 0) return 10;
            }
            return 0;
        }
    "#;
    let object = compile_source(source).expect("local string arrays emit ELF");
    let dir = std::env::temp_dir().join(format!(
        "minic-local-string-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "oracle"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).status().unwrap();
    fs::remove_dir_all(&dir).unwrap();
    assert!(run.success(), "local string initializer executable returned {run}");
}

#[test]
fn rejects_oversized_character_array_initializer() {
    let err=compile_source(r#"char text[2]="abc"; int main(void) { return text[0]; }"#)
        .unwrap_err();
    assert!(err.contains("string literal is too long"), "{err}");
}

#[test]
fn incomplete_char_array_redeclarations_compile() {
    emits_elf(r#"extern char text[]; char text[]="abc";
        int main(void) { return text[3]; }"#);
    emits_elf(r#"char text[]="abc"; extern char text[];
        int main(void) { return text[0]-'a'; }"#);
    emits_elf(r#"char text[4]; char text[]="abc";
        int main(void) { return text[2]-'c'; }"#);
}


#[test]
fn inline_structure_members_and_padding_compile() {
    emits_elf("int main(void) { struct Pair { char a; int b; long c; } v; v.a=2; v.b=17; v.c=19; return v.a+v.b+v.c-38; }");
    emits_elf("int main(void) { struct { int x; long y; } item; (&item)->x=11; (&item)->y=37; return item.x+item.y-48; }");
}

#[test]
fn nested_structs_and_arrays_compile() {
    emits_elf("int main(void) { struct { char first; struct { int a; long b; } inner; } item; item.inner.a=23; item.inner.b=41; return item.inner.a+item.inner.b-64; }");
    emits_elf("int main(void) { struct { char first; long value; } items[2]; items[1].value=27; items[0].first=5; return items[1].value+items[0].first-32; }");
}

#[test]
fn large_record_member_reads_and_designators_execute() {
    use std::process::Command;
    const N: usize = 64;
    let mut fields = String::new();
    let mut designators = String::new();
    let mut reads = String::new();
    for i in 0..N {
        fields.push_str(&format!(" int f{i};"));
        designators.push_str(&format!(" .f{i} = {i},"));
        reads.push_str(&format!(" total += p->f{i};"));
    }
    let expected: usize = 1 + 2 + 3 + 4 + 5 + (0..N).sum::<usize>();
    let last = N - 1;
    let source = format!(
        "struct Inner {{ int a; int b; }};\n\
         union Slot {{ int small; long wide; }};\n\
         struct Record {{\n\
             const int tag;\n\
             struct Inner inner;\n\
             union Slot slot;\n\
             int observed;{fields}\n\
         }};\n\
         int sum(struct Record *p) {{\n\
             int total = 0;\n\
             total += p->tag;\n\
             total += p->inner.a + p->inner.b;\n\
             total += p->slot.small + p->observed;\n\
             {reads}\n\
             return total;\n\
         }}\n\
         int main(void) {{\n\
             struct Record r = {{\n\
                 .tag = 1, .inner = {{ 2, 3 }}, .slot = {{ 4 }}, .observed = 5,\n\
                 {designators}\n\
             }};\n\
             return sum(&r) != {expected} || r.f0 != 0 || r.f{last} != {last};\n\
         }}\n"
    );
    let object = compile_source(&source).expect("compile large-record fixture");
    let dir = std::env::temp_dir().join(format!(
        "minic-member-lookup-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(
        run.status.success(),
        "large-record runtime check failed: {:?} {}",
        run.status, String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn tentative_global_structure_compiles() {
    emits_elf("struct Record { char a; int b; long c; } global; int main(void) { global.b=17; global.c=19; return global.a+global.b+global.c-36; }");
}

#[test]
fn structure_assignment_and_initialization_copies_every_field() {
    emits_elf("int main(void) { struct { char c; int i; long n; } a[2]; a[0].c=7; a[0].i=19; a[0].n=31; a[1]=a[0]; return a[1].c+a[1].i+a[1].n-57; }");
    emits_elf("int main(void) { struct { int a; long b; } x[2]; x[0].a=17; x[0].b=29; { struct { int a; long b; } *unused=0; } x[1]=x[0]; return x[1].a+x[1].b-46; }");
}

#[test]
fn aggregate_brace_initializers_emit_elf() {
    emits_elf("int a[4]={3,5}; int main(void) { return a[0]+a[1]+a[2]+a[3]-8; }");
    emits_elf("int a[]={3,5,7}; int main(void) { return a[2]-7; }");
    emits_elf("struct { char c; long n; int x; } g={3,19}; int main(void) { return g.c+g.n+g.x-22; }");
    emits_elf("int main(void) { struct { int a; long b; } v={17,29}; return v.a+v.b-46; }");
    emits_elf("int main(void) { int v[2][3]={{1,2,3},{4,5,6}}; return v[1][2]-6; }");
}

#[test]
fn union_objects_and_first_member_init_compile() {
    emits_elf("union { int i; long l; } v={7}; int main(void) { return v.i-7; }");
    emits_elf("int main(void) { union { char c; long l; } v; v.l=27; return v.l-27; }");
    emits_elf("int main(void) { union { int i; long l; } a[2]; a[0].i=17; a[1]=a[0]; return a[1].i-17; }");
    emits_elf("int main(void) { struct { char flag; union { long x; int y; } u; } v; v.flag=3; v.u.x=19; return v.flag+v.u.x-22; }");
}

#[test]
fn named_struct_tags_recursive_fields_and_forward_declarations_compile() {
    emits_elf("struct Node; struct Node { int value; struct Node *next; }; struct Node root; int main(void) { root.value=19; root.next=&root; return root.next->value-19; }");
    emits_elf("typedef struct Item Item; struct Item { long amount; }; Item value; int main(void) { value.amount=31; return value.amount-31; }");
    emits_elf("union U; union U { int x; long y; }; union U word; int main(void) { word.x=17; return word.x-17; }");
}

#[test]
fn enumerations_and_signed_values_compile() {
    emits_elf("enum Mode { OFF, ON=7, NEXT=ON+3, NEGATIVE=-1 }; enum Mode m=NEXT; int main(void) { return m-10; }");
    emits_elf("int main(void) { enum Local { FIRST=-1, SECOND, THIRD=SECOND+11 }; enum Local value=THIRD; return value-10; }");
}

#[test]
fn aggregate_pointer_fields_emit_multiple_relocations() {
    emits_elf("int target=19; struct Holder { int *ptr; char *text; } value={&target,\"hi\"}; int main(void) { return *value.ptr+value.text[1]-124; }");
    emits_elf("char *messages[2]={\"red\",\"blue\"}; int main(void) { return messages[0][0]+messages[1][0]-212; }");
    emits_elf("struct Node; struct Node { int value; struct Node *next; }; struct Node head={17,&head}; int main(void) { return head.next->value-17; }");
}

#[test]
fn by_value_aggregate_abi_accepts_register_and_memory_classes() {
    // INTEGER-class one/two-eightbyte aggregate imports can now be
    // referenced by address or called with their real ABI signatures.
    emits_elf("struct T { int x; }; struct T copy(struct T x);");
    emits_elf("union U { int x; long y; }; union U make(void);");
    emits_elf("struct T { int x; }; struct T copy(struct T x); int main(void) { return &copy == 0; }");
    emits_elf("union U { int x; long y; }; union U make(void); int main(void) { make(); return 0; }");

    // MEMORY-class results are passed via a hidden sret pointer. Unused
    // hosted prototypes still need no code generation.
    emits_elf("struct Large { long a,b,c; }; struct Large make_large(void);");
    emits_elf("struct Large { long a,b,c; }; struct Large make_large(void); int main(void) { make_large(); return 0; }");
    emits_elf("struct Large { long a,b,c; }; long consume(struct Large); int main(void) { struct Large x={1,2,3}; return consume(x); }");
    // Large MEMORY-class arguments are passed by address; the ABI itself has
    // no 4 KiB ceiling and large object copies use the libc helper.
    emits_elf(
        "struct Huge { long v[600]; }; long consume(struct Huge); int main(void) { struct Huge x; return consume(x); }"
    );
}

#[test]
fn enum_tagged_parameter_and_return_uses_scalar_abi() {
    emits_elf("enum Status { FIRST=3, SECOND=7 }; enum Status inc(enum Status x) { return x+1; } int main(void) { return inc(FIRST)-4; }");
}

#[test]
fn data_objects_emit_deterministic_elf_bytes_with_multiple_sections() {
    use object::{Object, ObjectSection};
    let source = r#"
        int a1 = 1;
        int a2 = 2;
        int a3 = 3;
        int a4 = 4;
        int z1;
        int z2;
        int z3;
        int z4;
        const char *s1 = "alpha";
        const char *s2 = "beta";
        const char *s3 = "gamma";
        _Thread_local int t1 = 5;
        _Thread_local int t2;
        int main(void) {
            return a1 + a2 + a3 + a4 + z1 + z2 + z3 + z4
                + s1[0] + s2[0] + s3[0] + t1 + t2;
        }
    "#;
    let baseline = compile_source(source).expect("compile deterministic fixture");
    assert_eq!(&baseline[..4], b"\x7fELF");
    let elf = object::File::parse(baseline.as_slice()).expect("valid ELF");
    let sections: Vec<_> = elf.sections().filter_map(|section| section.name().ok()).collect();
    for required in [".data", ".bss", ".rodata", ".tdata", ".tbss"] {
        assert!(sections.contains(&required), "missing {required}: {sections:?}");
    }
    for run in 1..32 {
        let rebuilt = compile_source(source).expect("recompile deterministic fixture");
        assert_eq!(rebuilt, baseline, "ELF bytes differ on rebuild {run}");
    }
}

#[test]
fn qualified_void_pointer_zero_casts_are_rejected_before_native_elf() {
    for source in [
        "void (*p)(void) = (const void *)0;",
        "void (*p)(void) = (volatile void *)0;",
        "int f(int b, int *p) { *(b ? (const void *)0 : p) = 7; return 1; }",
        "int f(int b, int *p) { *(b ? (volatile void *)0 : p) = 7; return 1; }",
    ] {
        let error = compile_source(source)
            .expect_err("qualified void pointer zero must not emit native ELF");
        assert!(error.contains("incompatible assignment")
            || error.contains("cannot dereference void pointer"),
            "unexpected error for {source}: {error}");
    }
    emits_elf(concat!(
        "void (*p)(void) = (void *)0;",
        "int f(int b, int *p) { *(b ? (void *)0 : p) = 7; return 1; }"
    ));
}

#[test]
fn inferred_incomplete_array_bounds_execute_with_deep_leaf_paths() {
    let source = r#"
        int matrix[][2] = {1,2,3,4};
        _Static_assert(sizeof(matrix) == 4*sizeof(int), "matrix bound");
        struct P { int x, y; };
        struct P points[] = {10,20,30,40};
        _Static_assert(sizeof(points) == 2*sizeof(struct P), "points bound");
        int mixed[][2] = {{1,2}, 5, 6};
        int designated[][2] = {[1][0]=7, 8, 9};
        int main(void) {
            int local[][2] = {1,2,3,4};
            if (sizeof matrix != 4*sizeof(int)) return 1;
            if (matrix[0][0] != 1 || matrix[0][1] != 2
                || matrix[1][0] != 3 || matrix[1][1] != 4) return 2;
            if (sizeof points != 2*sizeof(struct P)) return 3;
            if (points[0].x != 10 || points[0].y != 20
                || points[1].x != 30 || points[1].y != 40) return 4;
            if (sizeof mixed != 2*sizeof(int[2])) return 5;
            if (mixed[0][0] != 1 || mixed[0][1] != 2
                || mixed[1][0] != 5 || mixed[1][1] != 6) return 6;
            if (sizeof designated != 3*sizeof(int[2])) return 7;
            if (designated[1][0] != 7 || designated[1][1] != 8
                || designated[2][0] != 9) return 8;
            if (sizeof local != 4*sizeof(int)) return 9;
            if (local[0][0] != 1 || local[0][1] != 2
                || local[1][0] != 3 || local[1][1] != 4) return 10;
            return 0;
        }
    "#;
    let object = compile_source(source).expect("inferred bound program emits ELF");
    assert_eq!(&object[..4], b"\x7fELF");
    let dir = std::env::temp_dir().join(format!(
        "minic-inferred-bound-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "oracle"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).status().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(run.success());
}

#[test]
fn register_float_and_double_scalars_execute_like_automatic_locals() {
    let source = r#"
        double add_one(register double x) {
            register double y = x + 1.0;
            for (register double step = 0.0; step < 1.0; step += 0.5) {
                y += step;
            }
            return y;
        }
        float scale(register float x) {
            register float y = x * 2.0f;
            return y;
        }
        double inferred(register double x) {
            register __auto_type y = x * 3.0;
            return y;
        }
        int main(void) {
            register double value = add_one(1.5);
            register float scaled = scale(1.5f);
            if (value != 3.0) return 1;
            if (scaled != 3.0f) return 2;
            if (inferred(2.0) != 6.0) return 3;
            for (register double i = 0.0; i < 1.0; i += 0.5) {
                value += i;
            }
            return value == 3.5 ? 0 : 4;
        }
    "#;
    let object = compile_source(source).expect("register floating locals emit ELF");
    let dir = std::env::temp_dir().join(format!(
        "minic-register-float-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "oracle"]).output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).status().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(run.success());
    for source in [
        "double f(register double x) { return *&x; }",
        "int f(void) { register double a[2]; return 0; }",
        "struct S { int x; }; int f(void) { register struct S s; return s.x; }",
    ] {
        assert!(compile_source(source).is_err(), "{source}");
    }
}

#[test]
fn enum_tag_and_atomic_casts_match_typedef_codegen_and_gcc() {
    let source = r#"
        enum E { A = 0, B = 1 };
        typedef enum E E;
        enum E via_tag(int i) { return (enum E)i; }
        enum E via_alias(int i) { return (E)i; }
        unsigned long bits_tag(int i) { return (enum E)i; }
        unsigned long bits_alias(int i) { return (E)i; }
        typedef _Atomic int AI;
        int atomic_tag(int i) { return (_Atomic(int))i; }
        int atomic_alias(int i) { return (AI)i; }
        unsigned long atomic_bits(int i) { return (unsigned long)(_Atomic(int))i; }
    "#;
    let object = compile_source(source).expect("enum tag casts emit ELF");
    assert_eq!(&object[..4], b"\x7fELF");
    let ref_source = source
        .replace("via_tag(", "ref_via_tag(")
        .replace("via_alias(", "ref_via_alias(")
        .replace("bits_tag(", "ref_bits_tag(")
        .replace("bits_alias(", "ref_bits_alias(")
        .replace("atomic_tag(", "ref_atomic_tag(")
        .replace("atomic_alias(", "ref_atomic_alias(")
        .replace("atomic_bits(", "ref_atomic_bits(");
    let dir = std::env::temp_dir().join(format!(
        "minic-enum-cast-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    fs::write(dir.join("ref.c"), ref_source).unwrap();
    fs::write(dir.join("oracle.c"), r#"
        enum E { A = 0, B = 1 };
        typedef enum E E;
        enum E via_tag(int), via_alias(int), ref_via_tag(int), ref_via_alias(int);
        unsigned long bits_tag(int), bits_alias(int), ref_bits_tag(int), ref_bits_alias(int);
        typedef _Atomic int AI;
        int atomic_tag(int), atomic_alias(int), ref_atomic_tag(int), ref_atomic_alias(int);
        unsigned long atomic_bits(int), ref_atomic_bits(int);
        int main(void) {
            for (int i = -8; i < 8; ++i) {
                if (via_tag(i) != ref_via_tag(i)) return 1;
                if (via_alias(i) != ref_via_alias(i)) return 2;
                if (bits_tag(i) != ref_bits_tag(i)) return 3;
                if (bits_alias(i) != ref_bits_alias(i)) return 4;
                if (atomic_tag(i) != ref_atomic_tag(i)) return 5;
                if (atomic_alias(i) != ref_atomic_alias(i)) return 6;
                if (atomic_bits(i) != ref_atomic_bits(i)) return 7;
            }
            return 0;
        }
    "#).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["-std=c11", "-pedantic-errors", "ref.c", "oracle.c", "native.o", "-o", "oracle"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("oracle")).status().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(run.success());
}

const CONST_DATA_FIXTURE: &str = r#"
    const int k = 7;
    int rw = 8;
    const int *ptr = &k;
    int * const cptr = &rw;
    const int arr[3] = {1, 2, 3};
    const char msg[] = "hello";
    const char * const cstr = msg;
    const char * const lit = "world";
    struct Pair { int x; int y; };
    const struct Pair pair = {4, 5};
    struct MutablePair { int x; const int y; };
    struct MutablePair mpair = {6, 7};
    struct TextRecord { const char *text; int count; };
    const struct TextRecord trec = {"world", 5};
    const char * const names[2] = {"alpha", "beta"};
    const char * mutable_names[2] = {"gamma", "delta"};
    int mrw[2] = {8, 9};
    const int kz;
    int bss;
    volatile int vol = 10;
    const volatile int cvol = 11;
    _Thread_local int tls_rw = 12;
    _Thread_local const int tls_ro = 13;
    _Thread_local int tls_bss;
    _Thread_local const int tls_ro_bss;
    extern const int deferred_const;
    const int deferred_const = 14;
    extern int * const deferred_cptr;
    int * const deferred_cptr = &rw;
    int main(void) {
        if (k != 7 || rw != 8 || *ptr != 7 || *cptr != 8) return 1;
        if (arr[2] != 3 || msg[4] != 'o' || cstr[0] != 'h' || lit[4] != 'd') return 2;
        if (pair.x + pair.y != 9 || mpair.x + mpair.y != 13) return 3;
        if (trec.text[4] != 'd' || trec.count != 5) return 4;
        if (names[1][0] != 'b' || mutable_names[1][0] != 'd') return 5;
        if (mrw[1] != 9 || kz != 0 || bss != 0 || vol != 10 || cvol != 11) return 6;
        if (tls_rw != 12 || tls_ro != 13 || tls_bss != 0 || tls_ro_bss != 0) return 7;
        if (deferred_const != 14 || *deferred_cptr != 8) return 8;
        rw = 10;
        if (*cptr != 10) return 9;
        ptr = &rw;
        if (*ptr != 10) return 10;
        mutable_names[0] = msg;
        if (mutable_names[0][0] != 'h') return 11;
        vol = 15;
        if (vol != 15) return 12;
        bss = 16;
        if (bss != 16) return 13;
        return 0;
    }
"#;

#[test]
fn const_objects_use_readonly_sections_and_mutable_objects_stay_writable() {
    use object::{Object, ObjectSection, ObjectSymbol};
    let bytes = compile_source(CONST_DATA_FIXTURE).expect("compile const-section fixture");
    let elf = object::File::parse(bytes.as_slice()).expect("valid ELF");
    let check = |name: &str, expected_section: &str, expected_write: Option<bool>| {
        let symbol = elf.symbols()
            .find(|symbol| symbol.name().ok() == Some(name))
            .unwrap_or_else(|| panic!("missing symbol '{name}'"));
        let section = elf.section_by_index(symbol.section_index().unwrap())
            .unwrap_or_else(|_| panic!("missing section for '{name}'"));
        assert_eq!(section.name().unwrap(), expected_section, "symbol '{name}'");
        if let Some(expected_write) = expected_write {
            let flags = match section.flags() {
                object::SectionFlags::Elf { sh_flags, .. } => sh_flags.0,
                other => panic!("unexpected section flags for '{name}': {other:?}"),
            };
            assert_eq!(
                flags & object::elf::SHF_WRITE.0 != 0, expected_write,
                "writability of section for '{name}'"
            );
        }
    };
    for (name, section) in [
        ("k", ".rodata"),
        ("arr", ".rodata"),
        ("msg", ".rodata"),
        ("pair", ".rodata"),
        ("kz", ".rodata"),
        ("cvol", ".rodata"),
        ("deferred_const", ".rodata"),
    ] {
        check(name, section, Some(false));
    }
    for (name, section) in [
        ("rw", ".data"),
        ("ptr", ".data"),
        ("mpair", ".data"),
        ("mrw", ".data"),
        ("mutable_names", ".data"),
        ("vol", ".data"),
    ] {
        check(name, section, Some(true));
    }
    check("bss", ".bss", Some(true));
    for (name, section) in [
        ("cptr", ".data.rel.ro"),
        ("cstr", ".data.rel.ro"),
        ("lit", ".data.rel.ro"),
        ("trec", ".data.rel.ro"),
        ("names", ".data.rel.ro"),
        ("deferred_cptr", ".data.rel.ro"),
    ] {
        check(name, section, None);
    }
    for (name, section) in [
        ("tls_rw", ".tdata"),
        ("tls_ro", ".tdata"),
        ("tls_bss", ".tbss"),
        ("tls_ro_bss", ".tbss"),
    ] {
        check(name, section, None);
    }
    assert!(elf.section_by_name(".rela.data").expect(".rela.data").size() > 0);
    assert!(elf.section_by_name(".rela.data.rel.ro").expect(".rela.data.rel.ro").size() > 0);
}

#[test]
fn const_objects_link_and_run_with_readonly_relocations() {
    use std::process::Command;
    let object = compile_source(CONST_DATA_FIXTURE).expect("compile const-section fixture");
    let dir = std::env::temp_dir().join(format!(
        "minic-const-sections-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(
        run.status.success(),
        "const fixture runtime check failed: {:?} {}",
        run.status, String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn initialized_local_initializers_and_self_addresses_run_correctly() {
    use std::process::Command;
    let source = r#"
        struct Node { struct Node *self; int value; };
        struct Pair { int a; int b; };
        int check(int x) {
            int a = x;
            int *p = &a;
            struct Node node = { &node, x + 1 };
            struct Pair pair = { .a = x };
            const char *s = "ok";
            float f = 2.5f;
            volatile int v = x;
            return a == x && *p == x && node.self == &node
                && node.value == x + 1 && pair.a == x && pair.b == 0
                && s[1] == 'k' && f == 2.5f && v == x;
        }
        int main(void) { return check(5) ? 0 : 1; }
    "#;
    let object = compile_source(source).expect("compile initialized-local fixture");
    let dir = std::env::temp_dir().join(format!(
        "minic-initialized-locals-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"), object).unwrap();
    let link = Command::new("cc").current_dir(&dir)
        .args(["native.o", "-o", "native"])
        .output().unwrap();
    assert!(link.status.success(), "{}", String::from_utf8_lossy(&link.stderr));
    let run = Command::new(dir.join("native")).output().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(
        run.status.success(),
        "initialized-local runtime check failed: {:?} {}",
        run.status, String::from_utf8_lossy(&run.stderr)
    );
}

fn link_and_run_objects(label: &str, objects: &[&[u8]]) {
    let dir = std::env::temp_dir().join(format!(
        "minic-block-extern-{label}-{}-{}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()
    ));
    fs::create_dir(&dir).unwrap();
    let mut names = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        let name = format!("part{index}.o");
        fs::write(dir.join(&name), object).unwrap();
        names.push(name);
    }
    let mut link = Command::new("cc");
    link.current_dir(&dir).args(&names).args(["-o", "native"]);
    let output = link.output().unwrap();
    let link_ok = output.status.success();
    let link_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let run = if link_ok {
        Some(Command::new(dir.join("native")).output().unwrap())
    } else { None };
    fs::remove_dir_all(dir).unwrap();
    assert!(link_ok, "link failed for {label}: {link_stderr}");
    let run = run.expect("linked binary exists");
    assert!(
        run.status.success(),
        "runtime check failed for {label}: {:?} {}",
        run.status, String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn block_scope_extern_objects_link_run_and_avoid_local_storage_or_unused_symbols() {
    use object::{Object, ObjectSymbol};
    let same_tu = compile_source(r#"
        int shared = 42;
        static int hidden = 9;
        int read_shared(void) { extern int shared; return shared; }
        int shadowed(void) { int shared = 3; { extern int shared; return shared; } }
        int read_hidden(void) { extern int hidden; return hidden; }
        int read_array(void) {
            extern int values[];
            extern int values[2];
            return values[0] + values[1] + (int)sizeof values;
        }
        int values[2] = { 1, 2 };
        int main(void) {
            if (read_shared() != 42 || shadowed() != 42 || read_hidden() != 9) return 1;
            if (read_array() != 11) return 2;
            return 0;
        }
    "#).expect("same-TU block-scope extern fixture compiles");
    link_and_run_objects("same-tu", &[&same_tu]);

    let consumer = compile_source(r#"
        int read_shared(void) { extern int shared; return shared; }
        int bump_shared(void) { extern int shared; shared += 5; return shared; }
        int static_shared(void) {
            extern int shared;
            static int *pointer = &shared;
            return *pointer;
        }
    "#).expect("external-consumer block-scope extern fixture compiles");
    let provider = compile_source(r#"
        int shared = 37;
        int read_shared(void);
        int bump_shared(void);
        int static_shared(void);
        int main(void) {
            if (read_shared() != 37) return 1;
            if (static_shared() != 37) return 2;
            if (bump_shared() != 42 || read_shared() != 42) return 3;
            return 0;
        }
    "#).expect("external-provider fixture compiles");
    let elf = object::File::parse(consumer.as_slice()).expect("valid consumer ELF");
    assert!(elf.symbols().any(|symbol|
        symbol.name().ok() == Some("shared") && symbol.is_undefined()),
        "consumer must reference the linked external data symbol");
    link_and_run_objects("two-objects", &[&consumer, &provider]);

    let unused = compile_source(r#"
        int unused_function(void) {
            goto done;
            {
                extern int never_used;
                extern int other_dead;
            done:
                return 0;
            }
        }
        int main(void) { return unused_function(); }
    "#).expect("unused/dead block-scope extern fixture compiles");
    let elf = object::File::parse(unused.as_slice()).expect("valid unused ELF");
    for name in ["never_used", "other_dead"] {
        assert!(elf.symbols().all(|symbol| symbol.name().ok() != Some(name)),
            "unused block-scope extern '{name}' leaked into ELF symbols");
    }
    link_and_run_objects("unused-dead", &[&unused]);

    // Allocating a stack slot for a block-scope extern would exceed the
    // backend's 4 GiB automatic-storage guard; referencing the DataId must not.
    emits_elf(
        "int huge(void) { extern long huge_values[1000000000]; return (int)huge_values[0]; }"
    );
}

#[test]
fn pragma_pack_inside_records_completes_before_emitting_executable_layout() {
    let source = r#"
        struct StartPacked { char x;
        #pragma pack(push, 1)
            int a; int b;
        };
        #pragma pack(pop)
        _Static_assert(sizeof(struct StartPacked) == 9 && _Alignof(struct StartPacked) == 1,
            "start packed completion");

        #pragma pack(push, 1)
        struct EndNatural { char x;
        #pragma pack(pop)
            int a; int b;
        };
        _Static_assert(sizeof(struct EndNatural) == 12 && _Alignof(struct EndNatural) == 4,
            "end natural completion");

        struct CompletionOnly { char x;
        #pragma pack(push, 1)
            int a;
        #pragma pack(pop)
            char y;
        };
        _Static_assert(sizeof(struct CompletionOnly) == 12 && _Alignof(struct CompletionOnly) == 4,
            "intermediate push does not survive");

        struct FinalCap2 { char x;
        #pragma pack(push, 1)
            int a;
        #pragma pack(pop)
            int b;
        #pragma pack(push, 2)
            int c;
        };
        #pragma pack(pop)
        _Static_assert(sizeof(struct FinalCap2) == 14 && _Alignof(struct FinalCap2) == 2,
            "final cap applies to all fields");

        union PackedUnion { int a;
        #pragma pack(push, 1)
            char x;
        };
        #pragma pack(pop)
        _Static_assert(sizeof(union PackedUnion) == 4 && _Alignof(union PackedUnion) == 1,
            "packed union completion");

        #pragma pack(push, 1)
        union NaturalUnion { char x;
        #pragma pack(pop)
            int a;
        };
        _Static_assert(sizeof(union NaturalUnion) == 4 && _Alignof(union NaturalUnion) == 4,
            "natural union completion");

        #pragma pack(push, 1)
        struct Outer {
            struct Inner { char c; int i; } inner;
        #pragma pack(pop)
            int y;
        };
        _Static_assert(sizeof(struct Inner) == 5 && _Alignof(struct Inner) == 1,
            "nested inner completion");
        _Static_assert(sizeof(struct Outer) == 12 && _Alignof(struct Outer) == 4,
            "outer completion after pop");

        #pragma pack(push, 1)
        struct BetweenPacked { char c; int i; };
        #pragma pack(pop)
        struct AfterPop { char c; int i; };
        _Static_assert(sizeof(struct BetweenPacked) == 5 && _Alignof(struct BetweenPacked) == 1,
            "between-record pack");
        _Static_assert(sizeof(struct AfterPop) == 8 && _Alignof(struct AfterPop) == 4,
            "between-record pop");

        int main(void) {
            struct StartPacked sp;
            if ((long)((char *)&sp.a - (char *)&sp) != 1) return 1;
            if ((long)((char *)&sp.b - (char *)&sp) != 5) return 2;
            if (sizeof(sp) != 9 || _Alignof(struct StartPacked) != 1) return 3;
            struct EndNatural en;
            if ((long)((char *)&en.a - (char *)&en) != 4) return 4;
            if ((long)((char *)&en.b - (char *)&en) != 8) return 5;
            struct CompletionOnly co;
            if ((long)((char *)&co.a - (char *)&co) != 4) return 6;
            if ((long)((char *)&co.y - (char *)&co) != 8) return 7;
            struct FinalCap2 fc;
            if ((long)((char *)&fc.a - (char *)&fc) != 2) return 8;
            if ((long)((char *)&fc.b - (char *)&fc) != 6) return 9;
            if ((long)((char *)&fc.c - (char *)&fc) != 10) return 10;
            if (sizeof(fc) != 14 || _Alignof(struct FinalCap2) != 2) return 11;
            struct Outer outer;
            if ((long)((char *)&outer.y - (char *)&outer) != 8) return 12;
            if (sizeof(struct Inner) != 5 || _Alignof(struct Inner) != 1) return 13;
            struct BetweenPacked bp;
            if ((long)((char *)&bp.i - (char *)&bp) != 1) return 14;
            struct AfterPop ap;
            if ((long)((char *)&ap.i - (char *)&ap) != 4) return 15;
            return 0;
        }
    "#;
    let object = compile_source(source).expect("pack boundary fixture emits ELF");
    link_and_run_objects("pack-inside", &[&object]);
}
