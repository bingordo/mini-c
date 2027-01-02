//! Candidate-neutral correctness gate: compare expanded preprocessing tokens,
//! never compiler-specific whitespace or #line marker formatting.
#![cfg(feature = "internal-rcc")]
use std::{ffi::OsString, path::Path, sync::atomic::{AtomicU64, Ordering}, time::{SystemTime, UNIX_EPOCH}};

// Parallel differential cases must never share a temporary source directory.
static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
use mini_c_preprocess::{file, Config};

fn tokens(source: &str) -> Vec<String> {
    mini_c_syntax::lexer::scan(source).expect("valid C fixture tokens")
        .iter().map(|token| token.text.to_string()).collect()
}

/// Strict C99 source checking is separate from intentional GCC/Clang
/// command-line compatibility cases that trigger pedantic diagnostics.
#[derive(Clone, Copy)]
enum ReferenceMode {
    StrictC99,
    CommandLineRedefinition,
    Gnu99,
    StrictC11,
    Gnu11,
    StrictC17,
    Gnu17,
}

fn compare(fixture: &str, flags: &[&str]) {
    compare_mode(fixture, flags, ReferenceMode::StrictC99);
}

fn compare_mode(fixture: &str, flags: &[&str], mode: ReferenceMode) {
    let name = format!("mini-c-internal-cpp-{}-{}-{}",
        std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed));
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(dir.join("inc folder")).unwrap();
    std::fs::write(dir.join("inc folder").join("data.h"),
        "#ifndef DATA_H\n#define DATA_H\n#define HEADER_VALUE 23\n#endif\n").unwrap();
    std::fs::write(dir.join("inc folder").join("unguarded.h"),
        "int repeated_header;\n").unwrap();
    std::fs::write(dir.join("inc folder").join("once.h"),
        "#pragma once\nint only_once;\n").unwrap();
    let path = dir.join("sample.c");
    std::fs::write(&path, fixture).unwrap();
    let args: Vec<OsString> = std::iter::once(OsString::from("-E"))
        .chain(std::iter::once(OsString::from(
            format!("-I{}", dir.join("inc folder").display()))))
        .chain(flags.iter().map(OsString::from)).collect();
    // Keep ISO C99 fixtures strict. Explicit GNU compatibility fixtures use
    // GNU99 instead. Only the reference compilers receive dialect switches
    // unless the fixture already selects its standard explicitly.
    let mut reference_args = args.clone();
    if !flags.iter().any(|flag| flag.starts_with("-std=")) {
        reference_args.push(OsString::from(match mode {
            ReferenceMode::Gnu99 => "-std=gnu99",
            ReferenceMode::Gnu11 => "-std=gnu11",
            ReferenceMode::StrictC11 => "-std=c11",
            ReferenceMode::Gnu17 => "-std=gnu17",
            ReferenceMode::StrictC17 => "-std=c17",
            _ => "-std=c99",
        }));
    }
    // Both GCC and Clang diagnose consecutive non-identical -DNAME
    // definitions under -pedantic-errors, even though they still produce
    // a final expanded token stream. That deliberately non-normative
    // driver-compatibility fixture uses -pedantic (warnings only), while
    // every ISO C source conformance fixture stays fail-on-diagnostics.
    match mode {
        ReferenceMode::StrictC99 | ReferenceMode::StrictC11 | ReferenceMode::StrictC17 =>
            reference_args.push(OsString::from("-pedantic-errors")),
        ReferenceMode::CommandLineRedefinition => reference_args.push(OsString::from("-pedantic")),
        ReferenceMode::Gnu99 | ReferenceMode::Gnu11 | ReferenceMode::Gnu17 => {},
    }
    let external = file(Path::new(&path), &Config {
        executable: OsString::from("cc"), args: reference_args.clone(),
    });
    let clang = file(Path::new(&path), &Config {
        executable: OsString::from("clang"), args: reference_args,
    });
    let internal = file(Path::new(&path), &Config {
        executable: OsString::from("internal"), args,
    });
    let _ = std::fs::remove_dir_all(dir);
    let external = match external {
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => return,
        other => other.unwrap(),
    };
    let internal = internal.unwrap();
    let result = tokens(&internal);
    assert_eq!(result, tokens(&external),
        "internal/GCC preprocessing mismatch\nsource:\n{fixture}\ninternal:\n{internal}\nGCC:\n{external}");
    match clang {
        Ok(clang) => assert_eq!(result, tokens(&clang),
            "internal/Clang preprocessing mismatch\nsource:\n{fixture}\ninternal:\n{internal}\nClang:\n{clang}"),
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(error) => panic!("Clang rejected fixture: {error:?}\n{fixture}"),
    }
}

fn compare_header_fixture(main_name: &str, fixtures: &[(&str, &str)], flags: &[&str]) {
    let name = format!("mini-c-internal-cpp-headers-{}-{}-{}",
        std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed));
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (file_name, contents) in fixtures {
        std::fs::write(dir.join(file_name), contents).unwrap();
    }
    let path = dir.join(main_name);
    let args: Vec<OsString> = std::iter::once(OsString::from("-E"))
        .chain(std::iter::once(OsString::from(format!("-I{}", dir.display()))))
        .chain(flags.iter().map(OsString::from))
        .collect();
    let mut reference_args = args.clone();
    if !flags.iter().any(|flag| flag.starts_with("-std=")) {
        reference_args.push(OsString::from("-std=c99"));
    }
    reference_args.push(OsString::from("-pedantic-errors"));
    let external = file(&path, &Config {
        executable: OsString::from("cc"), args: reference_args.clone(),
    });
    let clang = file(&path, &Config {
        executable: OsString::from("clang"), args: reference_args,
    });
    let internal = file(&path, &Config {
        executable: OsString::from("internal"), args,
    });
    let external = match external {
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::remove_dir_all(dir);
                return;
            }
        other => other.unwrap(),
    };
    let internal = internal.unwrap();
    let result = tokens(&internal);
    if result != tokens(&external) {
        let _ = std::fs::remove_dir_all(dir);
        panic!("internal/GCC header preprocessing mismatch\ninternal:\n{internal}\nGCC:\n{external}");
    }
    match clang {
        Ok(clang) if result != tokens(&clang) => {
            let _ = std::fs::remove_dir_all(dir);
            panic!("internal/Clang header preprocessing mismatch\ninternal:\n{internal}\nClang:\n{clang}");
        }
        Ok(_) => {}
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let _ = std::fs::remove_dir_all(dir);
            panic!("Clang rejected header fixture: {error:?}");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn finite_conditional_cross_header_recursion_matches_reference() {
    compare_header_fixture(
        "main.c",
        &[
            ("main.c", "#define PHASE 0\n#include <a.h>\n"),
            (
                "a.h",
                "#if PHASE == 0\n\
                 #undef PHASE\n\
                 #define PHASE 1\n\
                 #include <b.h>\n\
                 #else\n\
                 int finished;\n\
                 #endif\n",
            ),
            ("b.h", "#include <a.h>\n"),
        ],
        &[],
    );
}

#[test]
fn seventeen_step_conditional_self_include_matches_reference() {
    let mut repeat = String::new();
    for step in 0..17 {
        let keyword = if step == 0 { "#if" } else { "#elif" };
        repeat.push_str(&format!(
            "{keyword} STEP == {step}\n\
             #undef STEP\n\
             #define STEP {next}\n\
             #include <repeat.h>\n",
            next = step + 1,
        ));
    }
    repeat.push_str("#else\nint finished;\n#endif\n");
    compare_header_fixture(
        "main.c",
        &[
            ("main.c", "#define STEP 0\n#include <repeat.h>\n"),
            ("repeat.h", repeat.as_str()),
        ],
        &[],
    );
}

#[test]
fn language_standard_predefines_match_reference_compilers() {
    let c11_probe = concat!(
        "#if __STDC_VERSION__ < 201112L\n",
        "#error requested C11 not active\n",
        "#endif\n",
        "int c11_ok = __STDC_VERSION__ == 201112L;\n",
    );
    compare_mode(c11_probe, &["-std=c11"], ReferenceMode::StrictC11);
    compare_mode(c11_probe, &["-std=gnu11"], ReferenceMode::Gnu11);

    let c99_probe = concat!(
        "#if __STDC_VERSION__ != 199901L\n",
        "#error requested C99 not active\n",
        "#endif\n",
        "int c99_ok = __STDC_VERSION__ == 199901L;\n",
    );
    compare_mode(c99_probe, &["-std=c99"], ReferenceMode::StrictC99);
    compare_mode(c99_probe, &["-std=gnu99"], ReferenceMode::Gnu99);

    let c17_probe = concat!(
        "#if __STDC_VERSION__ != 201710L\n",
        "#error requested C17 not active\n",
        "#endif\n",
        "int c17_ok = __STDC_VERSION__ == 201710L;\n",
    );
    compare_mode(c17_probe, &["-std=c17"], ReferenceMode::StrictC17);
    compare_mode(c17_probe, &["-std=gnu17"], ReferenceMode::Gnu17);
}

#[test]
fn macros_function_arguments_paste_and_stringify() {
    compare(r#"
#define JOIN(a,b) a##b
#define INDIRECT(a,b) JOIN(a,b)
#define VALUE test
#define STRINGIFY(a) #a
#define XSTR(a) STRINGIFY(a)
int JOIN(pre_,VALUE) = 1;
int INDIRECT(pre_,VALUE) = 2;
char *a = STRINGIFY(VALUE);
char *b = XSTR(VALUE);
"#, &[]);
}

#[test]
fn macro_recursion_and_nested_function_arguments() {
    compare(r#"
#define FIRST SECOND
#define SECOND FIRST
#define INC(x) ((x)+1)
#define TWICE(a) INC(INC(a))
int nested=TWICE(3);
int inert=FIRST;
"#, &[]);
}

#[test]
fn macro_argument_prescan_runs_once_per_invocation() {
    compare_mode(
        "#define PAIR(x) x,x\nPAIR(__COUNTER__)\n__COUNTER__\n",
        &[],
        ReferenceMode::Gnu99,
    );
}

#[test]
fn macro_argument_prescan_mixes_with_stringize_paste_and_variadics() {
    compare_mode(
        r#"
#define PAIR(x) x,x
#define PAIR_STR(x) x #x x
#define PAIR_PASTE(x) x ## _tail, x, #x, x
#define FIRST(x) #x x
#define PASTE_FIRST(x) x ## _p, x
#define VAR(...) __VA_ARGS__, __VA_ARGS__
#define VSTR(...) __VA_ARGS__ #__VA_ARGS__ __VA_ARGS__
#define ID(x) x
#define TWICE(x) x x
#define UNUSED(x) 42
#define STR(x) #x
#define CAT(a,b) a##b
PAIR_STR(__COUNTER__)
PAIR_PASTE(__COUNTER__)
FIRST(__COUNTER__)
PASTE_FIRST(__COUNTER__)
VAR(__COUNTER__)
VSTR(__COUNTER__)
PAIR(ID(__COUNTER__))
PAIR(TWICE(__COUNTER__))
ID(__COUNTER__)
UNUSED(__COUNTER__)
STR(__COUNTER__)
CAT(__COUNTER__,x)
__COUNTER__
"#,
        &[],
        ReferenceMode::Gnu99,
    );
}

#[test]
fn includes_conditions_and_cli_definitions() {
    compare(r#"
#include <data.h>
#include <data.h>
#if defined(FEATURE) && FEATURE == 17 && !defined(REMOVED)
int answer = HEADER_VALUE + FEATURE;
#else
#error missing macro state
#endif
"#, &["-DFEATURE=17", "-DREMOVED=1", "-UREMOVED"]);
}

#[test]
fn macro_invocation_empty_and_zero_parameter_edges_match_reference() {
    compare(r#"
#define EMPTY(x) 1
#define JOIN(a,b) a b
#define ZERO() 17
#define VAR(...) 8
int a = EMPTY();
int b = EMPTY(/**/);
int c = ZERO();
int d = ZERO( );
int e = JOIN(,2);
int f = JOIN(1,);
int g JOIN(,);
int h = VAR();
int i = VAR(1,2,3);
int j = VAR(,);
int k = EMPTY
(
);
"#, &[]);
}

#[test]
fn multiline_function_macros_and_variadics() {
    compare(r#"
#define ADD(a,b) ((a)+(b))
#define FORWARD(x,...) ADD(x, __VA_ARGS__)
int result = FORWARD(
    2,
    3
);
"#, &[]);
}

#[test]
fn zero_argument_macros_and_empty_arguments() {
    compare(r#"
#define VOID()
#define VALUE() 17
#define ID(x) x
#define ARG2(a,b) a + b
int first = VALUE();
int second = ID(23);
int third = ARG2(ID(3), ID(5));
int fourth = VALUE() VOID() + 1;
"#, &[]);
}

#[test]
fn conditional_bitwise_and_ternary_precedence() {
    compare(r#"
#define A 0x17
#define B 5
#if defined(A) && !defined(MISSING) && ((A >> 1) >= B) && ((A & 3) == 3)
int included = 11;
#elif 1
int wrong_branch = 0;
#else
#error unreachable
#endif
#if (0 ? 1 : (3 + 4 * 2)) == 11
int ternary_result = 7;
#endif
"#, &[]);
}

#[test]
fn comments_and_backslash_newline_translation_phases() {
    compare("#define ADD(a,b) ((a) + \\\n (b))\n\
        #define REPL /* comment */ 27\n\
        int answer = ADD(REPL, 3); // comment\n\
        int another = 1/**/+/**/2;\n", &[]);
}

#[test]
fn unguarded_headers_expand_multiple_times_but_pragma_once_does_not() {
    compare(r#"
#include <unguarded.h>
#include <unguarded.h>
#include <once.h>
#include <once.h>
int done = 1;
"#, &[]);
}

#[test]
fn adjacent_paste_and_stringification_preserve_c99_rules() {
    compare(r#"
#define CAT(a,b) a##b
#define XCAT(a,b) CAT(a,b)
#define STRING(x) #x
#define EXPAND_STRING(x) STRING(x)
#define VAL value
int CAT(pre_,VAL) = 1;
int XCAT(pre_,VAL) = 2;
char *s = STRING(VAL + 3);
char *t = EXPAND_STRING(VAL);
"#, &[]);
}

#[test]
fn line_directives_and_direct_builtin_line_values() {
    compare(r#"
#line 100 "virtual name.c"
int first = __LINE__;
int second = __LINE__;
"#, &[]);
}

#[test]
fn line_directive_uses_physical_terminator_after_splice() {
    compare(r#"#li??/
ne 100 "generated.c"
int first = __LINE__;
"#, &[]);
}

#[test]
fn line_and_file_builtins_in_object_function_and_indirect_macros() {
    compare(r#"
#line 100 "virtual name.c"
#define DIRECT_LINE __LINE__
#define WRAPPED_LINE(x) x
#define INDIRECT_LINE DIRECT_LINE
#define DIRECT_FILE __FILE__
#define WRAPPED_FILE(x) x
int first = DIRECT_LINE;
int second = WRAPPED_LINE(__LINE__);
int third = INDIRECT_LINE;
char *name1 = DIRECT_FILE;
char *name2 = WRAPPED_FILE(__FILE__);
"#, &[]);
}

#[test]
fn line_builtin_inside_macro_matches_gcc_when_invocation_is_fixed() {
    compare(r#"
#line 100 "virtual name.c"
int first = __LINE__;
int second = __LINE__;
#define WHICH_LINE __LINE__
int third = WHICH_LINE;
"#, &[]);
}

#[test]
fn builtins_after_paste_and_stringize_preserve_invocation_and_spelling() {
    compare(r#"
#define JOIN(a,b) a##b
#define STR(x) #x
#define EXPAND_STR(x) STR(x)
#define THROUGH(x) x
#define CALL_LINE() __LINE__
#line 320 "generated builtin caller.c"
char *raw = STR(__LINE__);
char *expanded = EXPAND_STR(__LINE__);
int pasted = JOIN(__LI,NE__);
int indirect = THROUGH(CALL_LINE());
int argument = THROUGH(__LINE__);
"#, &[]);
}

#[test]
fn object_function_macro_invocations_after_line_directives() {
    compare(r#"
#define LINE_A __LINE__
#define LINE_B LINE_A
#define FUNC(x) x
#define FILE_A __FILE__
#define FILE_B FILE_A
#line 61 "file first.c"
int first = FUNC(LINE_A);
int second = LINE_B;
char *name = FUNC(FILE_A);
#line 143 "file second.c"
int third = FUNC(LINE_B);
char *other = FILE_B;
"#, &[]);
}

#[test]
fn macro_builtin_in_nested_header_uses_invocation_not_definition_location() {
    // Header macro definition has a different physical filename and line
    // from the call site. Both __FILE__ and __LINE__ must use the caller.
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mini-c-macro-origins-{}-{nonce}", std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let header = dir.join("macro.h");
    let source = dir.join("source.c");
    std::fs::write(&header, "#define SHOW_LINE __LINE__\n#define SHOW_FILE __FILE__\n").unwrap();
    std::fs::write(&source,
        "#include \"macro.h\"\n#line 41 \"virtual-caller.c\"\nint n=SHOW_LINE;\nchar *f=SHOW_FILE;\n"
    ).unwrap();
    let args = vec![OsString::from("-E")];
    let reference = file(&source, &Config {
        executable: OsString::from("cc"), args: args.clone(),
    });
    let internal = file(&source, &Config {
        executable: OsString::from("internal"), args,
    });
    let _ = std::fs::remove_dir_all(dir);
    let reference = match reference {
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => return,
        other => other.unwrap(),
    };
    let internal = internal.unwrap();
    assert_eq!(tokens(&internal), tokens(&reference),
        "header macro invocation mismatch\ninternal:\n{internal}\nGCC:\n{reference}");
}

#[test]
fn command_line_defines_and_undefines_follow_last_operation() {
    // GCC applies -D and -U in argument order, including redefinition.
    // rcc's original options representation groups these by kind; the
    // Mini-C adapter must not reorder the user's command-line semantics.
    compare(r#"
#if FEATURE == 7
int final_feature = 7;
#else
#error macro override was not applied
#endif
"#, &["-DFEATURE=1", "-UFEATURE", "-DFEATURE=7"]);

    compare(r#"
#ifdef FEATURE
#error feature should have been undefined
#else
int feature_is_missing = 1;
#endif
"#, &["-DFEATURE=1", "-UFEATURE"]);
}

#[test]
fn command_line_macro_redefinitions_keep_last_value() {
    // Repeated -D is a toolchain CLI compatibility test, not an ISO C99
    // source conformance test: the reference tools legitimately warn.
    compare_mode("int last = NUMBER;\n", &[
        "-DNUMBER=17", "-DNUMBER=23",
    ], ReferenceMode::CommandLineRedefinition);
}

#[test]
fn macro_generated_include_is_expanded_before_header_lookup() {
    // The #include operand must be macro-expanded into a header-name.
    // The included header itself defines the guarded conditional value.
    compare(r#"
#define HEADER <data.h>
#include HEADER
#if HEADER_VALUE == 23
int from_header = HEADER_VALUE;
#else
#error macro_include_resolution_failed
#endif
"#, &[]);
}

#[test]
fn placemarker_token_pasting_and_indirect_expansion_follow_c99() {
    // C99 6.10.3.3: empty ## arguments behave as placemarkers; pasted raw
    // parameters differ from those expanded by an intermediate macro.
    compare(r#"
#define PASTE(a,b) a ## b
#define EXPAND(a,b) PASTE(a,b)
#define RIGHT suffix
#define ZERO
int PASTE(left_,RIGHT) = 1;
int EXPAND(right_,RIGHT) = 2;
int PASTE(empty_,) = 3;
int PASTE(,trailing) = 4;
int EXPAND(expanded_,ZERO) = 5;
"#, &[]);
}

fn next_random(state: &mut u64) -> u64 {
    // Deterministic xorshift64, with no external rand dependency.
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn macro_graph_fixture(seed: u64) -> String {
    let mut random = seed | 1;
    let a = next_random(&mut random) % 29 + 1;
    let b = next_random(&mut random) % 13 + 1;
    let c = next_random(&mut random) % 11 + 1;
    let depth = (next_random(&mut random) % 5 + 1) as usize;
    let mut fixture = format!(
        "/* seed: {seed} */\n\
         #define BASE {a}\n\
         #define FACTOR {b}\n\
         #define ADD(x,y) ((x)+(y))\n\
         #define MULTIPLY(x,y) ((x)*(y))\n\
         #define STRINGIZE(x) #x\n\
         #define EXPAND_STRINGIZE(x) STRINGIZE(x)\n\
         #define CONCAT(x,y) x##y\n\
         #define INDIRECT_CONCAT(x,y) CONCAT(x,y)\n\
         #define SUFFIX {c}\n"
    );
    for level in 0..depth {
        let prior = if level == 0 {
            "BASE".to_owned()
        } else {
            format!("LEVEL{}", level - 1)
        };
        // Each stage uses the preceding macro as a complete argument,
        // exercising nested rescanning and whitespace preservation.
        fixture.push_str(&format!(
            "#define LEVEL{level} ADD({prior}, FACTOR)\n"
        ));
    }
    fixture.push_str(&format!(
        "int result = MULTIPLY(LEVEL{}, SUFFIX);\n",
        depth - 1,
    ));
    fixture.push_str(
        "int CONCAT(raw_,SUFFIX) = 7;\n\
         int INDIRECT_CONCAT(expanded_,SUFFIX) = 11;\n\
         char *direct = STRINGIZE(SUFFIX);\n\
         char *indirect = EXPAND_STRINGIZE(SUFFIX);\n\
         #if defined(BASE) && ((BASE + FACTOR) > BASE)\n\
         int conditional = 1;\n\
         #else\n\
         #error wrong expansion result\n\
         #endif\n",
    );
    fixture
}

#[test]
fn seeded_macro_graph_differential_regressions() {
    // The default adds only four small compiler invocations to frequent CI.
    // A manual extended run can use MINI_C_CPP_SEED_COUNT=128; a failing
    // fixture prints its seed for deterministic, one-case reproduction.
    let count = std::env::var("MINI_C_CPP_SEED_COUNT")
        .ok().and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(4).clamp(1, 128);
    for index in 0..count {
        let seed = 0x619A_5A31_A4C3_E19Fu64
            .wrapping_add((index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let fixture = macro_graph_fixture(seed);
        compare(&fixture, &[]);
    }
}

#[test]
fn seeded_macro_graph_generator_is_reproducible() {
    let first = macro_graph_fixture(0x1234_5678);
    assert_eq!(first, macro_graph_fixture(0x1234_5678));
    assert_ne!(first, macro_graph_fixture(0x1234_5679));
    assert!(first.contains("/* seed: 305419896 */"));
    assert!(first.contains("#define ADD(x,y)"));
}

#[test]
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
fn gcc_lp64_integer_type_and_constant_predefines() {
    // GCC and Clang differ in their fast integer type choices.
    let dir = std::env::temp_dir().join(format!(
        "mini-c-predefined-types-{}-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("types.c");
    let mut names = vec!["__CHAR16_TYPE__".to_string(), "__CHAR32_TYPE__".into(),
        "__WCHAR_TYPE__".into(), "__WINT_TYPE__".into(), "__PTRDIFF_TYPE__".into(),
        "__INTPTR_TYPE__".into(), "__UINTPTR_TYPE__".into(),
        "__INTMAX_TYPE__".into(), "__UINTMAX_TYPE__".into(), "__SIG_ATOMIC_TYPE__".into()];
    for bits in [8, 16, 32, 64] {
        for sign in ["INT", "UINT"] {
            for family in ["", "_LEAST", "_FAST"] {
                names.push(format!("__{sign}{family}{bits}_TYPE__"));
            }
        }
    }
    for sign in ["INT", "UINT"] {
        for width in ["8", "16", "32", "64", "MAX"] {
            names.push(format!("__{sign}{width}_C(0x2a)"));
        }
    }
    // glibc's stdint.h repeats the GCC LP64 constructor definitions.
    // Accept identical replacement lists while retaining predefined state.
    let source = format!("#define __INT64_C(c) c ## L\n#define __UINT64_C(c) c ## UL\n{}",
                         names.join(";\n"));
    std::fs::write(&path, source).unwrap();
    let reference = std::process::Command::new("gcc")
        .args(["-E", "-P", "-std=c99", "-m64"]).arg(&path).output();
    let internal = file(&path, &Config {
        executable: OsString::from("internal"),
        args: vec!["-E".into(), "--cpp-target=x86_64".into(), "-nostdinc".into()],
    });
    std::fs::remove_dir_all(&dir).unwrap();
    let internal = internal.unwrap();
    for name in &names {
        assert!(!internal.contains(name.split('(').next().unwrap()), "unexpanded {name}");
    }
    let reference = match reference {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        result => result.unwrap(),
    };
    assert!(reference.status.success(), "{:?}", reference.stderr);
    assert_eq!(tokens(&internal), tokens(&String::from_utf8(reference.stdout).unwrap()));
}

#[test]
fn predefined_dump_uses_real_macro_table_and_cli_undefines() {
    let args = ["--cpp-target=x86_64", "-nostdinc", "-DTEST_DUMP=17", "-U__LP64__"]
        .map(OsString::from);
    let dump = mini_c_preprocess::internal_rcc::predefined_macro_dump(&args).unwrap();
    assert!(dump.lines().any(|line| line == "#define TEST_DUMP 17"));
    assert!(dump.lines().any(|line| line == "#define __CHAR16_TYPE__ short unsigned int"));
    assert!(dump.lines().any(|line| line == "#define __LINE__ <dynamic>"));
    assert!(!dump.lines().any(|line| line.starts_with("#define __LP64__ ")));
    assert!(dump.lines().any(|line| line == "#define __INT64_C(c) c ## L"));
    assert!(dump.lines().any(|line| line == "#define __UINT8_C(c) c"));
}

#[test]
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
fn gcc_lp64_integer_and_floating_abi_predefines() {
    let dump = mini_c_preprocess::internal_rcc::predefined_macro_dump(
        &["--cpp-target=x86_64".into(), "-nostdinc".into()]).unwrap();
    let mut names: Vec<String> = [
        "__SCHAR_MAX__",
        "__SHRT_MAX__",
        "__WCHAR_MAX__",
        "__WCHAR_MIN__",
        "__WINT_MAX__",
        "__WINT_MIN__",
        "__SIZE_MAX__",
        "__PTRDIFF_MAX__",
        "__INTPTR_MAX__",
        "__UINTPTR_MAX__",
        "__INTMAX_MAX__",
        "__UINTMAX_MAX__",
        "__SIZEOF_SHORT__",
        "__SIZEOF_SIZE_T__",
        "__SIZEOF_PTRDIFF_T__",
        "__SIZEOF_WCHAR_T__",
        "__SIZEOF_WINT_T__",
        "__SCHAR_WIDTH__",
        "__SHRT_WIDTH__",
        "__INT_WIDTH__",
        "__LONG_WIDTH__",
        "__LONG_LONG_WIDTH__",
        "__SIZE_WIDTH__",
        "__PTRDIFF_WIDTH__",
        "__INTPTR_WIDTH__",
        "__INTMAX_WIDTH__",
        "__WCHAR_WIDTH__",
        "__WINT_WIDTH__",
        "__INT_MAX__",
        "__LONG_MAX__",
        "__LONG_LONG_MAX__",
        "__BYTE_ORDER__",
        "__SIG_ATOMIC_TYPE__",
        "__SIG_ATOMIC_MAX__",
        "__SIG_ATOMIC_MIN__",
        "__SIG_ATOMIC_WIDTH__",
        "__ELF__",
        "__x86_64",
        "__amd64",
        "__linux",
        "__unix",
        "__unix__",
        "__FLT_RADIX__",
        "__DECIMAL_DIG__",
        "__FLOAT_WORD_ORDER__",
        "__SIZEOF_FLOAT__",
        "__SIZEOF_DOUBLE__",
        "__SIZEOF_LONG_DOUBLE__",
    ].into_iter().map(String::from).collect();
    for bits in [8, 16, 32, 64] {
        for family in ["", "_LEAST", "_FAST"] {
            for signedness in ["INT", "UINT"] {
                names.push(format!("__{signedness}{family}{bits}_MAX__"));
            }
            if !family.is_empty() {
                names.push(format!("__INT{family}{bits}_WIDTH__"));
            }
        }
    }
    for format in ["FLT", "DBL", "LDBL"] {
        for property in ["DIG", "MANT_DIG", "DECIMAL_DIG", "MIN_EXP", "MAX_EXP",
                         "MIN_10_EXP", "MAX_10_EXP", "MIN", "MAX", "EPSILON",
                         "DENORM_MIN", "NORM_MAX"] {
            names.push(format!("__{format}_{property}__"));
        }
    }

    // Presence is tested even if GCC is not installed. When available,
    // compare against GCC's independently initialized macro table rather
    // than duplicating the production constants in this regression.
    let gcc = std::process::Command::new("gcc")
        .args(["-std=c99", "-m64", "-dM", "-E", "-x", "c", "/dev/null"]).output();
    let reference = match gcc {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        result => {
            let output = result.unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            Some(String::from_utf8(output.stdout).unwrap())
        }
    };
    for name in names {
        let prefix = format!("#define {name} ");
        let actual = dump.lines().find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing {name}"));
        if let Some(reference) = &reference {
            let expected = reference.lines().find_map(|line| line.strip_prefix(&prefix))
                .unwrap_or_else(|| panic!("GCC missing {name}"));
            assert_eq!(tokens(actual), tokens(expected), "{name}");
        }
    }
}

#[test]
fn x86_lp64_float_predefines_do_not_leak_to_other_targets() {
    for target in ["aarch64", "rv64im", "wasm32"] {
        let dump = mini_c_preprocess::internal_rcc::predefined_macro_dump(
            &[format!("--cpp-target={target}").into(), "-nostdinc".into()]).unwrap();
        for name in ["__LDBL_MANT_DIG__", "__LDBL_MAX__", "__SIZEOF_LONG_DOUBLE__"] {
            assert!(!dump.lines().any(|line| line.starts_with(&format!("#define {name} "))),
                    "x86-only {name} leaked into {target}");
        }
    }
}

#[test]
fn gnu_dollar_identifiers_match_gcc_and_clang() {
    compare_mode(r#"
#define a$b 17
#define $fn(x) x
#define CAT(a,b) a ## b
#define STR(x) #x
int a$1 = a$b;
int $ = $fn(23);
int CAT(p,$b) = CLI$VALUE;
char *s = STR(a$b);
"#, &["-DCLI$VALUE=31"], ReferenceMode::Gnu99);
}

#[test]
fn macro_and_directive_constraints_are_diagnosed() {
    let dir = std::env::temp_dir().join(format!(
        "mini-c-macro-constraints-{}-{}",
        std::process::id(), NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.c");
    for (source, diagnostic) in [
        ("#define INC(x) ((x)+1)\nint INC;\nint read_value(void) { return INC(1,2); }\n", "argument slots"),
        ("#define F(a,b) a+b\nF(1)\n", "argument slots"),
        ("#define F(a) a\nF(1,2)\n", "argument slots"),
        ("#define F(a,b) a+b\nF(1,2,3)\n", "argument slots"),
        ("#define F() 1\nF(1)\n", "argument slots"),
        ("#define F() 1\nF(,)\n", "argument slots"),
        ("#define F(a) a\nF(1\n", "unterminated macro invocation"),
        ("#define F(a) a\nF(\n", "unterminated macro invocation"),
        ("#define F(a) a\nF((1)\n", "unterminated macro invocation"),
        ("#define F(a) a\n#if F(1,2)\n#endif\n", "argument slots"),
        ("#define F(x) ## x\n", "cannot begin or end"),
        ("#define F(x) x ##\n", "cannot begin or end"),
        ("#define F(x) # y\n", "must be followed by a macro parameter"),
        ("#define __VA_ARGS__ 1\n", "reserved __VA_ARGS__ macro name"),
        ("#define F(__VA_ARGS__) 1\n", "reserved __VA_ARGS__ parameter name"),
        ("#if 0\n#else junk\n#endif\n", "unexpected tokens after conditional directive"),
        ("#if 1\n#endif junk\n", "unexpected tokens after conditional directive"),
        ("#line 1 L\"wide\"\n", "line directive"),
        ("#if 123456789012345678901\n#endif\n", "overflows uintmax_t"),
        ("#if '\\x123' == 0x123\n#endif\n", "numeric escape exceeds"),
        ("#define macro\\uD800\n", "invalid universal character name"),
        ("#define macro\\u123\n", "invalid universal character name"),
    ] {
        std::fs::write(&path, source).unwrap();
        for compiler in ["cc", "clang"] {
            let result = file(&path, &Config {
                executable: OsString::from(compiler),
                args: ["-E", "-std=c99", "-pedantic-errors"].into_iter().map(OsString::from).collect(),
            });
            match result {
                Err(mini_c_preprocess::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {},
                Err(mini_c_preprocess::Error::Failed { code: Some(code), .. }) if code != 0 => {},
                Err(error) => panic!("{compiler} reference failed unexpectedly: {error}"),
                Ok(output) => panic!("{compiler} accepted malformed invocation: {output}"),
            }
        }
        let result = file(&path, &Config {
            executable: OsString::from("internal"),
            args: vec![OsString::from("-E")],
        });
        let error = result.expect_err("internal preprocessor accepted malformed invocation");
        assert!(format!("{error:?}").contains(diagnostic), "{source}: {error:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn long_literal_macro_region_matches_reference_tokens() {
    let mut source = String::from("#define NUMBER 27\n#define EMPTY\n");
    for i in 0..1_500 {
        source.push_str(&format!("int v{i} = EMPTY NUMBER + __LINE__;\n"));
    }
    compare(&source, &[]);
}

#[test]
fn conditional_conversion_and_character_escapes_match_reference() {
    compare(r#"
#if (1 ? -1 : 0U) <= 0 || (0 ? 0U : -1) <= 0
#error incorrect conditional conversion
#endif
#if '\123' != 83 || '\x1b' != '\033'
#error character escape mismatch
#endif
#if 'ab' != '\x61\x62' || '\aa' != '\7\x61'
#error multi-character constant mismatch
#endif
int ok;
"#, &[]);
}

#[test]
fn c99_trigraph_splices_and_digraph_operators_match_reference() {
    compare(r#"
??=define F(a) a
%:define STR(x) %: x
%:define JOIN(a,b) a %:%: b
int ab??/
cd = F(3);
int JOIN(va,lue) = 4;
char *s = STR(<:);
char *t = "ab??/
cd";
"#, &[]);
}

#[test]
fn c99_intmax_width_matches_reference() {
    compare(r#"
#if ~0U != 18446744073709551615U
#error unsigned intmax width
#endif
#if 0xffffffffffffffff <= 0 || (0xffffffffffffffff + 1) != 0
#error hexadecimal unsigned conversion
#endif
int ok;
"#, &[]);
}

#[test]
fn c99_ucn_macro_identity_and_wide_character_constants() {
    compare(r#"
#define macro\u5B57 9
#define macro\U00006F22 99
#define F(arg\u5B57) arg\U00005b57
#define S(arg\u5B57) #arg\U00005b57
int values[] = { macro\u5b57, macro\U00005B57, macro\U00006f22, F(12) };
const char *text = S(123);
#if !defined(macro\U00005b57) || !defined macro\u6f22
#error inconsistent macro identity
#endif
#if !defi\
ned(macro\u5b57)
#error line-spliced defined
#endif
#ifdef macro\u5b57
int ifdef_ok;
#endif
#undef macro\U00005b57
#ifdef macro\u5B57
#error undef failed
#endif
#if L'\u5B57' != 0x5b57 || L'\U00006f22' != 0x6f22
#error incorrect wide UCN constant
#endif
int done;
"#, &[]);
}

#[test]
fn c99_raw_utf8_and_ucn_macro_identity() {
    compare(r#"
#define café 13
#define macro\u5b57 29
#define F(é) \u00e9
int values[] = { caf\u00e9, macro字, F(41) };
#if !defined(caf\u00e9) || !defined(macro字)
#error inconsistent UTF-8 and UCN identity
#endif
#undef macro字
#ifdef macro\u5b57
#error undef identity mismatch
#endif
"#, &[]);
}

#[test]
fn has_include_feature_guards_and_probes_match_reference() {
    compare(r#"
#if defined(__has_include)
int feature_detected;
#else
#error __has_include unavailable to defined()
#endif
#ifdef __has_include
int feature_detected_too;
#else
#error __has_include unavailable to ifdef
#endif
#if !defined __has_include_next
#error __has_include_next unavailable to defined()
#endif
#ifndef __has_include
#error __has_include unavailable to ifndef
#endif
#ifdef __has_include_next
int next_feature_detected;
#endif
#if __has_include(<data.h>)
int present_angle;
#else
#error present angle header missed
#endif
#if __has_include("data.h")
int present_quoted;
#else
#error present quoted header missed
#endif
#if __has_include(<rcc_no_such_header_480.h>)
#error missing header reported present
#else
int absent_angle;
#endif
#if __has_include(<data.h>) && __has_include(<rcc_no_such_header_480.h>)
#error bad header combination
#endif
#if __has_include_next(<stddef.h>)
int next_present;
#else
#error successor stddef header missed
#endif
#if __has_include_next(<rcc_no_such_next_480.h>)
#error missing successor header reported present
#else
int next_absent;
#endif
int after;
"#, &[]);
}

#[test]
fn c99_annex_d_rejects_invalid_identifier_ucns() {
    let dir = std::env::temp_dir().join(format!(
        "mini-c-annex-d-{}-{}",
        std::process::id(), NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.c");
    for source in [
        r"#define \u0660 1",
        r"#define x\u2603 1",
        r"#define x\U0001f600 1",
    ] {
        std::fs::write(&path, format!("{source}\n")).unwrap();
        let result = file(&path, &Config {
            executable: OsString::from("internal"),
            args: vec![OsString::from("-E")],
        });
        let error = result.expect_err("internal preprocessor accepted invalid Annex D UCN");
        assert!(format!("{error:?}").contains("invalid universal character name"), "{source}: {error:?}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn gnu_named_variadic_macros_match_reference() {
    let fixture = "#define GROUP(tag, members...) tag members\nGROUP(int, a, b);\n";
    compare_mode(fixture, &["-std=gnu99"], ReferenceMode::Gnu99);
    compare_mode(fixture, &["-D_GNU_SOURCE"], ReferenceMode::Gnu99);
}
