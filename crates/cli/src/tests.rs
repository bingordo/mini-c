//! Driver tests for option parsing, diagnostics, and compilation behavior.
    use super::*;
    use std::ffi::OsString;


    #[cfg(feature = "internal-cpp")]
    #[test]
    fn opt_in_bounded_cpp_pipe_checks_macros_headers_and_lexical_origins() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-direct-cpp-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.c");
        std::fs::write(dir.join("defs.h"), "#define PLUS1(x) ((x)+1)\n").unwrap();
        std::fs::write(&root, "#include \"defs.h\"\ntypedef int T;\nT value = PLUS1\n(41);\nint f(void) { return value; }\n").unwrap();
        let config = preprocess::Config {
            executable: "internal-stream".into(),
            args: vec!["-E", "-nostdinc"].into_iter().map(Into::into).collect(),
        };
        assert!(check(root.to_str().unwrap(), Some(&config)).is_ok());
        assert!(check_recovering(root.to_str().unwrap(), Some(&config), 4).is_ok());
        let old = preprocess::Config {
            executable: "internal".into(), args: config.args.clone(),
        };
        assert!(check(root.to_str().unwrap(), Some(&old)).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn streaming_prunes_origins_without_losing_deferred_inline_diagnostics() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-direct-prune-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.c");
        let batch = preprocess::Config {
            executable: "internal".into(), args: vec!["-E".into(), "-nostdinc".into()],
        };
        let stream = preprocess::Config {
            executable: "internal-stream".into(), args: batch.args.clone(),
        };
        // Both deferred forms point into an earlier external item; the
        // first also needs the macro invocation and definition excerpts.
        for (prefix, message) in [
            ("#line 88 \"logical.h\"\n#define DECL inline int\nDECL missing(void);\n",
             "requires a definition"),
            ("#line 22 \"body.c\"\n#define LOCAL static int storage\ninline int f(void) { LOCAL; return storage; }\n",
             "inline-only definition cannot define modifiable static object"),
        ] {
            let mut text = prefix.to_owned();
            for n in 0..200 {
                text.push_str(&format!("int g{n}(void) {{ return {n}; }}\n"));
            }
            std::fs::write(&root, text).unwrap();
            let expected = check(root.to_str().unwrap(), Some(&batch)).unwrap_err();
            let actual = check(root.to_str().unwrap(), Some(&stream)).unwrap_err();
            assert!(expected.contains(message), "{expected}");
            assert_eq!(actual, expected);
            // The complete earlier line and macro notes must still exist.
            assert!(actual.contains("in expansion of macro"), "{actual}");
        }
        // A comma group's common prefix and parser lookahead must not be
        // pruned before its final declarator has been checked.
        std::fs::write(&root, "int a, b, c = ;\n").unwrap();
        assert_eq!(check(root.to_str().unwrap(), Some(&batch)).unwrap_err(),
                   check(root.to_str().unwrap(), Some(&stream)).unwrap_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn opt_in_bounded_cpp_pipe_reports_late_error_and_logical_file() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-direct-late-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.c");
        let config = preprocess::Config {
            executable: "internal-stream".into(),
            args: vec!["-E", "-nostdinc"].into_iter().map(Into::into).collect(),
        };
        std::fs::write(&root,
            "#line 77 \"generated.c\"\nint first;\n#error late_failure\n"
        ).unwrap();
        let failure = check(root.to_str().unwrap(), Some(&config)).unwrap_err();
        assert!(failure.contains("late_failure"), "{failure}");
        std::fs::write(&root,
            "#line 123 \"virtual.c\"\nint f(void) { return missing; }\n"
        ).unwrap();
        let failure = check(root.to_str().unwrap(), Some(&config)).unwrap_err();
        assert!(failure.contains("virtual.c:123"), "{failure}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn opt_in_bounded_cpp_pipe_accepts_atomic_integers_and_rejects_unsupported_types() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-direct-atomic-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("atomic.c");
        let config = preprocess::Config {
            executable: "internal-stream".into(),
            args: vec!["-E", "-nostdinc"].into_iter().map(Into::into).collect(),
        };

        // C11 atomic integer declarations are now part of the supported
        // semantic type system, including in the streaming checker.
        std::fs::write(&root, "int first;\n_Atomic int counter;\n").unwrap();
        assert!(check(root.to_str().unwrap(), Some(&config)).is_ok());
        assert!(check_recovering(root.to_str().unwrap(), Some(&config), 4).is_ok());

        // Unsupported atomic storage must still fail rather than allowing
        // the preceding valid declaration to hide a late semantic error.
        std::fs::write(&root, "int first;\n_Atomic float counter;\n").unwrap();
        let failure = check(root.to_str().unwrap(), Some(&config)).unwrap_err();
        assert!(failure.contains("atomic.c:2:"), "{failure}");
        let failure = check_recovering(root.to_str().unwrap(), Some(&config), 4).unwrap_err();
        assert!(failure.contains("error[T0001]"), "{failure}");

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cli_accepts_atomic_aggregate_pointer_transport_and_rejects_value_ops() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-atomic-aggregate-pointers-{}.c", std::process::id(),
        ));
        let prefix = "typedef struct { unsigned char n; } S;\ntypedef _Atomic(S) AS;\n";
        let valid = format!(concat!(
            "{prefix}",
            "AS *p;\n",
            "AS *selected;\n",
            "int equal(AS *q) {{ return p == q; }}\n",
            "void store(AS **slot, AS *value) {{ *slot = value; }}\n",
            "extern _Bool probe(volatile AS *);\n",
            "int call(void) {{ return probe(0); }}\n",
            "int main(void) {{ store(&selected, p); AS *q = selected; return equal(q); }}\n",
        ), prefix = prefix);
        std::fs::write(&path, valid).unwrap();
        check(path.to_str().unwrap(), None).unwrap_or_else(|error|
            panic!("pointer transport rejected: {error}"));
        for (body, expected) in [
            ("AS object;\n", "atomic aggregate storage or executable use requires backend support"),
            ("void f(AS *p) { *p; }\n", "atomic aggregate storage or executable use requires backend support"),
            ("void f(AS *p) { *p = *p; }\n", "atomic aggregate storage or executable use requires backend support"),
            ("int f(AS *p) { return p->n; }\n", "member access of atomic aggregate is unsupported"),
        ] {
            std::fs::write(&path, format!("{prefix}{body}")).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{body}: {error}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cli_compare_exchange_weak_flag_accepts_scalars_and_rejects_non_scalar() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-atomic-weak-{}.c", std::process::id(),
        ));
        std::fs::write(&path, concat!(
            "int runtime_int(int *p, int *e, int w) { return __atomic_compare_exchange_n(p, e, 1, w, 5, 5); }\n",
            "int constant_two(int *p, int *e) { return __atomic_compare_exchange_n(p, e, 1, 2, 5, 5); }\n",
            "int constant_zero(int *p, int *e) { return __atomic_compare_exchange_n(p, e, 1, 0, 5, 5); }\n",
            "int constant_negative(int *p, int *e) { return __atomic_compare_exchange_n(p, e, 1, -3, 5, 5); }\n",
            "int runtime_bool(int *p, int *e, _Bool w) { return __atomic_compare_exchange_n(p, e, 1, w, 5, 5); }\n",
            "int runtime_float(int *p, int *e, double w) { return __atomic_compare_exchange_n(p, e, 1, w, 5, 5); }\n",
            "int constant_float(int *p, int *e) { return __atomic_compare_exchange_n(p, e, 1, 1.5, 5, 5); }\n",
            "int runtime_ptr(int *p, int *e, void *w) { return __atomic_compare_exchange_n(p, e, 1, w, 5, 5); }\n",
            "int by_address(int *p, int *e, int *d, int w) { return __atomic_compare_exchange(p, e, d, w, 5, 5); }\n",
        )).unwrap();
        check(path.to_str().unwrap(), None).unwrap_or_else(|error|
            panic!("scalar weak flags rejected: {error}"));
        for (source, expected) in [
            (
                "typedef struct { int x; } S;\nint f(int *p, int *e, S w) { return __atomic_compare_exchange_n(p, e, 1, w, 5, 5); }\n",
                "weak compare-exchange flag requires a scalar expression",
            ),
            (
                "int f(int *p, int *e, int w) { return __atomic_compare_exchange_n(p, e, 1, w, 5, 3); }\n",
                "invalid C11 success/failure memory-order",
            ),
            (
                "int f(int *p, int *e) { return __atomic_compare_exchange_n(p, e, 1, 1/0, 5, 5); }\n",
                "invalid atomic weak compare-exchange flag",
            ),
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{source}: {error}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cli_accepts_gnu_malloc_default_and_equivalent_deallocator_indexes() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-malloc-deallocator-{}.c", std::process::id(),
        ));
        std::fs::write(&path, concat!(
            "void drop(void *);\n",
            "void *default_index(void) __attribute__((malloc(drop)));\n",
            "void *decimal_index(void) __attribute__((malloc(drop, 1)));\n",
            "void *unsigned_index(void) __attribute__((malloc(drop, 1U)));\n",
            "void *hex_index(void) __attribute__((malloc(drop, 0x1)));\n",
            "void *octal_index(void) __attribute__((malloc(drop, 01)));\n",
            "void *signed_index(void) __attribute__((malloc(drop, +1)));\n",
            "void *alias_index(void) __attribute__((__malloc__(drop, 1UL)));\n",
            "int use(void) { return default_index() != 0 && decimal_index() != 0",
            " && unsigned_index() != 0 && hex_index() != 0 && octal_index() != 0",
            " && signed_index() != 0 && alias_index() != 0; }\n",
        )).unwrap();
        check(path.to_str().unwrap(), None).unwrap_or_else(|error|
            panic!("valid malloc deallocator indexes rejected: {error}"));
        for source in [
            "void drop(void *); void *f(void) __attribute__((malloc(drop, 0)));\n",
            "void drop(void *); void *f(void) __attribute__((malloc(drop, 0x0)));\n",
            "void drop(void *); void *f(void) __attribute__((malloc(drop, -1)));\n",
            "void drop(void *); void *f(void) __attribute__((malloc(drop, 1UU)));\n",
            "void drop(void *); int x __attribute__((malloc(drop, 1)));\n",
        ] {
            std::fs::write(&path, source).unwrap();
            assert!(check(path.to_str().unwrap(), None).is_err(), "accepted {source}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn preprocessor_flags_parse_without_shell_splitting() {
        let options = parse_options([
            "check", "-I", "include dir", "-DNAME=one two;$(touch never)",
            "-D", "OTHER=42", "-UOLD", "-U", "OBSOLETE",
            "--cpp=clang", "--cpp-arg=-undef", "source.c",
        ].into_iter().map(str::to_owned)).unwrap();
        let cpp = options.cpp.unwrap();
        assert_eq!(cpp.executable, OsString::from("clang"));
        assert_eq!(cpp.args, vec![
            "-E", "-Iinclude dir", "-DNAME=one two;$(touch never)",
            "-DOTHER=42", "-UOLD", "-UOBSOLETE", "-undef", "-std=c11",
        ].into_iter().map(OsString::from).collect::<Vec<_>>());
        assert_eq!(options.paths, ["source.c"]);
        assert_eq!(options.max_errors, None);

        let default = parse_options(["check", "a.c"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(default.cpp.unwrap().executable, OsString::from(
            if cfg!(feature = "internal-cpp") { "internal" } else { "cc" }
        ));
        let fallback = parse_options(["check", "--cpp=cc", "a.c"]
            .into_iter().map(str::to_owned)).unwrap();
        assert_eq!(fallback.cpp.unwrap().executable, OsString::from("cc"));
        let raw = parse_options(["check", "--cpp=none", "a.c"]
            .into_iter().map(str::to_owned)).unwrap();
        assert!(raw.cpp.is_none());
        let after_end = parse_options(["check", "--cpp=none", "--", "-file.c"]
            .into_iter().map(str::to_owned)).unwrap();
        assert_eq!(after_end.paths, ["-file.c"]);
    }

    #[test]
    fn parse_options_forwards_language_standard_to_all_cpp_modes() {
        for executable in ["internal", "internal-stream", "cc"] {
            for (flag, expected) in [
                (None, "-std=c11"),
                (Some("-std=c11"), "-std=c11"),
                (Some("-std=gnu11"), "-std=gnu11"),
                (Some("-std=c99"), "-std=c99"),
                (Some("-std=gnu99"), "-std=gnu99"),
                (Some("-std=c17"), "-std=c17"),
            ] {
                let mut args = vec!["check".to_owned(), format!("--cpp={executable}")];
                if let Some(flag) = flag { args.push(flag.to_owned()); }
                args.push("source.c".to_owned());
                let options = parse_options(args).unwrap();
                let config = options.cpp.unwrap();
                assert_eq!(config.executable, OsString::from(executable));
                assert_eq!(config.args.last(), Some(&OsString::from(expected)),
                    "{executable} {flag:?}");
                assert_eq!(options.mode, GnuExtensions::from_std_flag(expected).unwrap(),
                    "{executable} {flag:?}");
            }
        }
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn cli_language_standard_predefines_match_internal_stream_and_external_cpp() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-standard-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let c11_path = dir.join("c11.c");
        let c99_path = dir.join("c99.c");
        std::fs::write(&c11_path, concat!(
            "#if __STDC_VERSION__ < 201112L\n",
            "#error requested C11 not active\n",
            "#endif\n",
            "int c11_ok = __STDC_VERSION__ == 201112L;\n",
        )).unwrap();
        std::fs::write(&c99_path, concat!(
            "#if __STDC_VERSION__ != 199901L\n",
            "#error requested C99 not active\n",
            "#endif\n",
            "int c99_ok = __STDC_VERSION__ == 199901L;\n",
        )).unwrap();
        let mut modes = vec!["internal", "internal-stream"];
        if std::process::Command::new("cc").arg("--version").output().is_ok() {
            modes.push("cc");
        }
        for cpp in modes {
            for (path, flag, expected_ok) in [
                (&c11_path, None, true),
                (&c11_path, Some("-std=c11"), true),
                (&c11_path, Some("-std=gnu11"), true),
                (&c11_path, Some("-std=c99"), false),
                (&c11_path, Some("-std=gnu99"), false),
                (&c99_path, None, false),
                (&c99_path, Some("-std=c11"), false),
                (&c99_path, Some("-std=gnu11"), false),
                (&c99_path, Some("-std=c99"), true),
                (&c99_path, Some("-std=gnu99"), true),
            ] {
                let mut args = vec!["check".to_owned(), format!("--cpp={cpp}")];
                if let Some(flag) = flag { args.push(flag.to_owned()); }
                args.push(path.to_string_lossy().into_owned());
                let options = parse_options(args).unwrap();
                let result = check_with_mode(
                    path.to_str().unwrap(), options.cpp.as_ref(),
                    &options.warnings, options.mode,
                );
                assert_eq!(result.is_ok(), expected_ok,
                    "{cpp} {flag:?} {}: {result:?}",
                    path.file_name().unwrap().to_string_lossy());
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn cli_dump_predefined_honors_language_standard() {
        let dump = |flag: &str| preprocess::internal_rcc::predefined_macro_dump(&[
            OsString::from("--cpp-target=x86_64"),
            OsString::from("-nostdinc"),
            OsString::from(flag),
        ]).unwrap();
        assert!(dump("-std=c11").lines().any(|line| line == "#define __STDC_VERSION__ 201112L"));
        assert!(dump("-std=gnu11").lines().any(|line| line == "#define __STDC_VERSION__ 201112L"));
        assert!(dump("-std=c99").lines().any(|line| line == "#define __STDC_VERSION__ 199901L"));
    }

    #[test]
    fn cli_rejects_qualified_void_pointer_zero_casts() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-qualified-void-{}.c", std::process::id(),
        ));
        for (source, expected) in [
            ("void (*p)(void) = (const void *)0;\n", "incompatible assignment"),
            ("void (*p)(void) = (volatile void *)0;\n", "incompatible assignment"),
            ("int f(int b, int *p) { *(b ? (const void *)0 : p) = 7; return 1; }\n",
             "cannot dereference void pointer"),
            ("int f(int b, int *p) { *(b ? (volatile void *)0 : p) = 7; return 1; }\n",
             "cannot dereference void pointer"),
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{source}: {error}");
        }
        std::fs::write(&path, concat!(
            "void (*p)(void) = (void *)0;\n",
            "int f(int b, int *p) { *(b ? (void *)0 : p) = 7; return 1; }\n",
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        std::fs::remove_file(&path).unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn cli_infers_incomplete_array_bounds_from_brace_elision() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-inferred-bound-{}.c", std::process::id(),
        ));
        std::fs::write(&path, concat!(
            "int matrix[][2] = {1,2,3,4};\n",
            "_Static_assert(sizeof(matrix) == 4*sizeof(int), \"matrix bound\");\n",
            "struct P { int x; int y; };\n",
            "struct P points[] = {1,2,3,4};\n",
            "_Static_assert(sizeof(points) == 2*sizeof(struct P), \"points bound\");\n",
            "int mixed[][2] = {{1,2},3,4};\n",
            "_Static_assert(sizeof(mixed) == 2*sizeof(int[2]), \"mixed bound\");\n",
            "int designated[][2] = {[1][0]=8,9,10};\n",
            "_Static_assert(sizeof(designated) == 3*sizeof(int[2]), \"designated bound\");\n",
            "int local(void) { int a[][2] = {1,2,3,4}; return sizeof(a); }\n"
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        assert!(result.is_ok(), "{result:?}");
        std::fs::write(&path, concat!(
            "int matrix[][2] = {1,2,3,4};\n",
            "_Static_assert(sizeof(matrix) == 8*sizeof(int), \"doubled bound\");\n"
        )).unwrap();
        let error = check(path.to_str().unwrap(), None).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(error.contains("static assertion failed: \"doubled bound\""), "{error}");
    }

    #[test]
    fn cli_accepts_register_floating_parameters_and_locals() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-register-float-{}.c", std::process::id(),
        ));
        std::fs::write(&path, concat!(
            "double f(register double x) { register double y = x + 1.0; return y; }\n",
            "float g(register float x) { register float y = x + 1.0f; return y; }\n",
            "long double h(register long double x) { ",
            "register long double y = x + 1.0L; return y; }\n",
            "int main(void) { double f(register double); ",
            "return f(1.0) == 2.0 ? 0 : 1; }\n"
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        assert!(result.is_ok(), "{result:?}");
        for (source, expected) in [
            ("double f(register double x) { return *&x; }\n",
             "cannot take address of register"),
            ("int g(void) { register double a[2]; return 0; }\n",
             "register local currently requires"),
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{source}: {error}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cli_tag_only_diagnostics_report_source_line_and_column_span() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-tag-spans-{}.c", std::process::id(),
        ));
        for (source, expected) in [
            (
                "int line_one;\nstruct S { int x; };\nstruct S { int y; };\n",
                ":3:1: error: redefinition of aggregate tag 'S'",
            ),
            (
                "int line_one;\nunion U { int x; };\nunion U { int y; };\n",
                ":3:1: error: redefinition of aggregate tag 'U'",
            ),
            (
                "int line_one;\nenum E { A };\nenum E { B };\n",
                ":3:1: error: redefinition of aggregate tag 'E'",
            ),
            (
                "int line_one;\nstruct T;\nunion T;\n",
                ":3:1: error: conflicting tag kind for 'T'",
            ),
            (
                "int line_one;\nstruct T;\nunion T { int a; };\n",
                ":3:1: error: conflicting tag kind for 'T'",
            ),
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{source}: {error}");
            assert!(!error.contains(":0:"), "{source}: {error}");
        }
        std::fs::write(&path, concat!(
            "struct Node;\n",
            "struct Node { int x; };\n",
            "union Data;\n",
            "union Data { int y; };\n",
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        assert!(result.is_ok(), "{result:?}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cli_declares_forward_tag_in_sizeof_pointer_type_name() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-forward-tag-{}.c", std::process::id(),
        ));
        std::fs::write(&path, concat!(
            "enum { pointer_bytes = sizeof(struct Future *) };\n",
            "struct Future { int n; };\n",
            "_Static_assert(pointer_bytes == sizeof(void *), \"size\");\n",
            "int local(void) { int n = sizeof(struct Local *); ",
            "struct Local { int x; }; struct Local value = {3}; ",
            "return n + value.x; }\n"
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        assert!(result.is_ok(), "{result:?}");
        for (source, expected) in [
            ("int a = sizeof(struct Future);\n",
             "incomplete struct, union or enum tag"),
            ("struct S; int a = sizeof(union S *);\n", "conflicting tag kind"),
            ("int a = sizeof(enum Missing *);\n", "unknown aggregate tag"),
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{source}: {error}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn shadow_warning_is_promoted_to_error_only_when_requested() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let path = std::env::temp_dir().join(format!("mini-c-shadow-{}-{}.c",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::write(&path,
            "int global; int f(int arg) { int global = arg; return global; }\n").unwrap();
        let check = |flags: &[&str]| {
            let mut policy = WarningPolicy::default();
            for flag in flags { policy.apply_flag(flag).unwrap(); }
            check_with_policy(path.to_str().unwrap(), None, &policy)
        };
        assert!(check(&[]).is_ok());
        assert!(check(&["-Wall", "-Werror"]).is_ok(), "-Wshadow stays opt-in");
        assert!(check(&["-Wshadow"]).is_ok());
        assert!(check(&["-Wshadow", "-Werror"])
            .unwrap_err().contains("warnings treated as errors"));
        assert!(check(&["-Wshadow", "-Werror", "-Wno-shadow"]).is_ok());
        assert!(check(&["-Wno-shadow", "-Werror", "-Wshadow"])
            .unwrap_err().contains("warnings treated as errors"));
        assert!(check(&["-Werror=shadow"])
            .unwrap_err().contains("warnings treated as errors"));
        assert!(check(&["-Werror=shadow", "-Wno-shadow"]).is_ok());
        assert!(check(&["-Werror=shadow", "-Wno-error=shadow"]).is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn targeted_werror_promotes_only_one_warning_class() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let path = std::env::temp_dir().join(format!("mini-c-werror-group-{}-{}.c",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::write(&path,
            "int f(int unused) { int local = 1; return 0; }\n").unwrap();
        let filename = path.to_str().unwrap();
        let mut policy = WarningPolicy::default();
        policy.apply_flag("-Wextra").unwrap();
        policy.apply_flag("-Wall").unwrap();
        policy.apply_flag("-Werror=unused-parameter").unwrap();
        assert!(check_with_policy(filename, None, &policy).is_err());
        policy.apply_flag("-Wno-error=unused-parameter").unwrap();
        assert!(check_with_policy(filename, None, &policy).is_ok());
        policy.apply_flag("-Werror=unused-variable").unwrap();
        assert!(check_with_policy(filename, None, &policy).is_err());
        policy.apply_flag("-Wno-unused-variable").unwrap();
        assert!(check_with_policy(filename, None, &policy).is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn gnu_unused_object_attribute_suppresses_only_unused_diagnostics() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-unused-object-{}-{}.c", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_nanos()));
        let filename = path.to_str().unwrap();
        // GCC 14 oracle: accepted with -std=gnu11 -Wall -Wextra -Werror.
        let source = r#"
static int x __attribute__((unused));
static int __attribute__((unused)) y;
__attribute__((unused)) static int z;
typedef int unused_typedef __attribute__((unused));
int f(int p __attribute__((unused)),
      int __attribute__((unused)) q,
      __attribute__((unused)) int r) {
    int a __attribute__((unused));
    int __attribute__((unused)) b;
    __attribute__((unused)) int c;
    int set_but_unused __attribute__((unused));
    set_but_unused = 1;
    static int local_static __attribute__((unused));
    return 1;
}
"#;
        std::fs::write(&path, source).unwrap();
        let mut policy = WarningPolicy::default();
        policy.apply_flag("-Wall").unwrap();
        policy.apply_flag("-Wextra").unwrap();
        policy.apply_flag("-Werror").unwrap();
        assert!(check_with_policy(filename, None, &policy).is_ok(),
            "attributed unused objects: {:?}", check_with_policy(filename, None, &policy));
        let strict = check_with_mode(filename, None, &WarningPolicy::default(),
            GnuExtensions::Disabled).unwrap_err();
        assert!(strict.contains("-std=gnu11"), "{strict}");

        std::fs::write(&path, "int f(int p) { int local = 1; return 0; }\n").unwrap();
        let control = check_with_policy(filename, None, &policy).unwrap_err();
        assert!(control.contains("warnings treated as errors"), "{control}");

        for (invalid, message) in [
            ("int f(void) { int y __attribute__((pure)); return 1; }\n",
             "GNU function attribute requires a function declarator"),
            ("int f(void) { int y __attribute__((unused(1))); return 1; }\n",
             "unsupported arguments to GNU attribute 'unused'"),
            ("int f(void) { int y __attribute__((unknown_extension)); return 1; }\n",
             "unsupported GNU attribute"),
            ("int f(void) { int y __attribute__((weak)); return 1; }\n",
             "GNU symbol attribute requires a file-scope declarator"),
        ] {
            std::fs::write(&path, invalid).unwrap();
            let failure = check_with_policy(filename, None, &policy).unwrap_err();
            assert!(failure.contains(message), "expected '{message}', got: {failure}");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn c_warning_umbrella_matrix_matches_gcc_leaf_and_severity_rules() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-warning-umbrella-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let compare = dir.join("compare.c");
        let conversion = dir.join("conversion.c");
        std::fs::write(&compare,
            "int f(int a, unsigned int b, int unused) { return a < b; }\n").unwrap();
        std::fs::write(&conversion,
            "unsigned int g(int a) { return a; }\nfloat h(double x) { return x; }\n").unwrap();
        let run = |path: &std::path::Path, flags: &[&str]| {
            let mut policy = WarningPolicy::default();
            for flag in flags { policy.apply_flag(flag).unwrap(); }
            check_with_policy(path.to_str().unwrap(), None, &policy)
        };

        assert!(run(&compare, &["-Wall", "-Werror"]).is_ok());
        assert!(run(&compare, &["-Wextra", "-Werror"]).is_err());
        assert!(run(&compare, &["-Wextra", "-Wno-sign-compare", "-Werror"]).is_ok());
        assert!(run(&compare, &["-Wall", "-Wextra", "-Werror"]).is_err());
        assert!(run(&compare,
            &["-Wall", "-Wextra", "-Wno-sign-compare", "-Werror"]).is_err());
        assert!(run(&compare,
            &["-Wall", "-Wextra", "-Wno-unused-parameter", "-Werror"]).is_err());
        assert!(run(&compare,
            &["-Wall", "-Wextra", "-Wno-sign-compare", "-Wno-unused-parameter", "-Werror"]).is_ok());
        assert!(run(&compare, &["-Wsign-compare", "-Werror"]).is_err());
        assert!(run(&compare, &["-Wunused-parameter", "-Werror"]).is_err());
        assert!(run(&compare, &["-Werror=unused-parameter"]).is_err());
        assert!(run(&compare,
            &["-Wall", "-Wextra", "-Wno-unused", "-Wno-sign-compare", "-Werror"]).is_ok());
        assert!(run(&compare, &["-Wall", "-Wextra", "-Wno-unused", "-Werror"]).is_err());
        assert!(run(&compare, &["-Wextra", "-Wunused", "-Werror"]).is_err());

        assert!(run(&conversion, &["-Wconversion", "-Werror"]).is_err());
        assert!(run(&conversion,
            &["-Wconversion", "-Wno-sign-conversion", "-Wno-float-conversion", "-Werror"]).is_ok());
        assert!(run(&conversion,
            &["-Wconversion", "-Wno-sign-conversion", "-Werror"]).is_err());
        assert!(run(&conversion,
            &["-Wconversion", "-Wno-float-conversion", "-Werror"]).is_err());
        assert!(run(&conversion, &["-Werror=conversion"]).is_err());
        let signed_only = dir.join("signed.c");
        std::fs::write(&signed_only, "unsigned int g(int a) { return a; }\n").unwrap();
        assert!(run(&signed_only, &["-Wno-conversion", "-Wsign-conversion", "-Werror"]).is_err());
        assert!(run(&signed_only, &["-Wsign-conversion", "-Wno-conversion", "-Werror"]).is_err());
        assert!(run(&signed_only, &["-Wconversion", "-Wno-sign-conversion", "-Werror"]).is_ok());
        let floating = dir.join("floating.c");
        std::fs::write(&floating, "float h(double x) { return x; }\n").unwrap();
        assert!(run(&floating, &["-Wconversion", "-Wno-float-conversion", "-Werror"]).is_ok());
        assert!(run(&floating, &["-Werror=conversion"]).is_err());
        assert!(run(&floating, &["-Werror=conversion", "-Wno-error=float-conversion"]).is_ok());

        let pragma = dir.join("pragma.c");
        std::fs::write(&pragma,
            "#pragma GCC diagnostic ignored \"-Wsign-compare\"\n\
             int f(int a, unsigned int b) { return a < b; }\n").unwrap();
        assert!(run(&pragma,
            &["-Wextra", "-Werror"]).is_ok());
        std::fs::write(&pragma,
            "#pragma GCC diagnostic error \"-Wsign-compare\"\n\
             int f(int a, unsigned int b) { return a < b; }\n").unwrap();
        assert!(run(&pragma, &[]).is_err());
        std::fs::write(&pragma,
            "#pragma GCC diagnostic ignored \"-Wsign-conversion\"\n\
             unsigned int g(int a) { return a; }\n").unwrap();
        assert!(run(&pragma, &["-Wconversion", "-Wno-float-conversion", "-Werror"]).is_ok());
        std::fs::write(&pragma,
            "#pragma GCC diagnostic ignored \"-Wconversion\"\n\
             unsigned int g(int a) { return a; }\n").unwrap();
        assert!(run(&pragma, &["-Wconversion", "-Werror"]).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn warning_options_are_parsed_without_leaking_to_cpp() {
        let opts = parse_options([
            "check", "-Wall", "-Wextra", "-Werror",
            "-Wno-shadow", "--cpp=none", "sample.c",
        ].into_iter().map(str::to_owned)).unwrap();
        assert!(opts.warnings.wall);
        assert!(opts.warnings.wextra);
        assert!(opts.warnings.warnings_as_errors);
        assert!(!opts.warnings.enabled("shadow"));
        assert!(opts.warnings.enabled("unused-variable"));
        assert!(opts.warnings.enabled("unused-parameter"));
        assert!(opts.cpp.is_none());
        assert!(parse_options([
            "check", "-Wformat", "sample.c",
        ].into_iter().map(str::to_owned)).is_err());
    }

    #[test]
    fn invalid_preprocessor_options_fail_before_execution() {
        for values in [
            vec!["check", "--cpp=none", "-DNAME=1", "file.c"],
            vec!["check", "-I", "" , "file.c"],
            vec!["check", "-D", "file.c"],
            vec!["check", "--cpp=", "file.c"],
            vec!["check", "--cpp-arg=", "file.c"],
            vec!["check", "--max-errors=-1", "file.c"],
            vec!["check", "--unknown", "file.c"],
            vec!["check", "--cpp=none"],
        ] {
            assert!(parse_options(values.into_iter().map(str::to_owned)).is_err());
        }
    }

    #[test]
    fn external_cc_preprocessing_includes_macros_and_maps_errors() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mini-c cpp with spaces {} {nonce}", std::process::id()));
        std::fs::create_dir_all(dir.join("include folder")).unwrap();
        let header = dir.join("include folder").join("config.h");
        let nested = dir.join("include folder").join("nested.h");
        let source = dir.join("source file.c");
        std::fs::write(&nested, "#define HEADER_VALUE 17\n").unwrap();
        std::fs::write(&header, "#include \"nested.h\"\n").unwrap();
        std::fs::write(&source,
            "#include <config.h>\n#if FEATURE != 19\n#error wrong_feature\n#endif\n#ifdef OLD\n#error old_macro\n#endif\nint result = HEADER_VALUE+FEATURE;\n"
        ).unwrap();
        let arguments = vec![
            "check".to_owned(), "--cpp=cc".to_owned(), "-I".to_owned(),
            dir.join("include folder").to_string_lossy().into_owned(),
            "-DFEATURE=19".to_owned(), "-DOLD=1".to_owned(),
            "-U".to_owned(), "OLD".to_owned(),
            source.to_string_lossy().into_owned(),
        ];
        let options = parse_options(arguments).unwrap();
        assert_eq!(options.cpp.as_ref().unwrap().executable, OsString::from("cc"));
        let outcome = check(source.to_str().unwrap(), options.cpp.as_ref());
        assert!(outcome.is_ok(), "{outcome:?}");

        std::fs::write(&nested, "int invalid = ;\n").unwrap();
        let failure = check(source.to_str().unwrap(), options.cpp.as_ref()).unwrap_err();
        assert!(failure.contains("nested.h:1"), "{failure}");
        assert!(failure.contains("error"), "{failure}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn default_cpp_driver_checks_hosted_stdio_without_external_preprocessor() {
        let input = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/glibc-s12/hello_stdio.c");
        if !cfg!(target_os = "linux") || !Path::new("/usr/include/stdio.h").is_file() {
            return;
        }
        let args = vec![
            "check".to_string(), "-D_GNU_SOURCE".to_string(),
            input.display().to_string(),
        ];
        let options = parse_options(args).unwrap();
        assert_eq!(options.cpp.as_ref().unwrap().executable, OsString::from("internal"));
        check(&options.paths[0], options.cpp.as_ref()).unwrap();
    }

    #[cfg(all(feature = "internal-cpp", target_os = "linux"))]
    #[test]
    fn unchanged_musl_memmem_passes_checked_frontend() {
        // The original musl source exercises multiple helpers, complex
        // pointer arithmetic, shifts, statement expressions, and system
        // declarations. Do not modify the fixture or preprocess it by hand.
        let input = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/musl-s10/string/memmem.c");
        if !Path::new("/usr/include/string.h").is_file() {
            return;
        }
        let opts = parse_options([
            "check".to_owned(), "--cpp=internal".to_owned(),
            input.to_string_lossy().into_owned(),
        ]).unwrap();
        let result = check(&opts.paths[0], opts.cpp.as_ref());
        assert!(result.is_ok(), "unchanged musl memmem.c: {result:?}");
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_driver_checks_macro_expanded_translation_unit() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!("mini-c-driver-internal-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("program.c");
        std::fs::write(&source, "#define INC(x) ((x)+1)\nint f(void) { return INC(16); }\n").unwrap();
        let opts = parse_options(["check", "--cpp=internal",
            source.to_str().unwrap()].into_iter().map(str::to_owned)).unwrap();
        let result = check(&opts.paths[0], opts.cpp.as_ref());
        let _ = std::fs::remove_dir_all(dir);
        assert!(result.is_ok(), "{result:?}");
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_many_conditions_keep_branches_and_diagnostic_lines() {
        use std::time::{SystemTime, UNIX_EPOCH};
        const CONDITIONS: usize = 1_024;
        let dir = std::env::temp_dir().join(format!(
            "mini-c-conditions-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("conditions.c");
        let mut source = String::from("#define PRESENT 1\n");
        for i in 0..CONDITIONS {
            match i % 4 {
                0 => source.push_str(&format!("#if 1\nint c{i};\n#endif\n")),
                1 => source.push_str(&format!(
                    "#if defined(PRESENT)\nint c{i};\n#else\n#error defined_present_failed\n#endif\n"
                )),
                2 => source.push_str(&format!(
                    "#if !defined(MISSING) && !MISSING\nint c{i};\n#else\n#error missing_folded_wrong\n#endif\n"
                )),
                _ => source.push_str(&format!(
                    "#if __has_include(<stddef.h>)\nint c{i};\n#else\n#error has_include_failed\n#endif\n"
                )),
            }
        }
        source.push_str("int sentinel = 7;\n");
        std::fs::write(&root, &source).unwrap();
        let batch = preprocess::Config {
            executable: "internal".into(),
            args: vec!["-E".into(), "-nostdinc".into()],
        };
        let stream = preprocess::Config {
            executable: "internal-stream".into(),
            args: batch.args.clone(),
        };
        assert!(check(root.to_str().unwrap(), Some(&batch)).is_ok(), "batch internal CPP");
        assert!(check(root.to_str().unwrap(), Some(&stream)).is_ok(), "streaming internal CPP");

        let bad_line = source.lines().count() + 1;
        source.push_str("int bad = ;\n");
        std::fs::write(&root, source).unwrap();
        for (label, config) in [("internal", &batch), ("internal-stream", &stream)] {
            let error = check(root.to_str().unwrap(), Some(config)).unwrap_err();
            assert!(
                error.contains(&format!("conditions.c:{bad_line}:")),
                "{label} diagnostic line: {error}"
            );
            assert!(error.contains("expected expression"), "{label}: {error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_finite_conditional_include_recursion_matches_cc() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-finite-includes-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.h"),
            "#if PHASE == 0\n\
             #undef PHASE\n\
             #define PHASE 1\n\
             #include <b.h>\n\
             #else\n\
             int finished;\n\
             #endif\n",
        )
        .unwrap();
        std::fs::write(dir.join("b.h"), "#include <a.h>\n").unwrap();
        let cross_main = dir.join("cross.c");
        std::fs::write(&cross_main, "#define PHASE 0\n#include <a.h>\n").unwrap();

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
        std::fs::write(dir.join("repeat.h"), repeat).unwrap();
        let repeat_main = dir.join("repeat_main.c");
        std::fs::write(&repeat_main, "#define STEP 0\n#include <repeat.h>\n").unwrap();

        let args = vec![
            OsString::from("-E"),
            OsString::from("-nostdinc"),
            OsString::from(format!("-I{}", dir.display())),
        ];
        let internal = preprocess::Config { executable: "internal".into(), args: args.clone() };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(), args: args.clone(),
        };
        let cc = preprocess::Config { executable: "cc".into(), args };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        for (label, config) in [("internal", &internal), ("internal-stream", &streamed)] {
            for (fixture, path) in [("cross", &cross_main), ("repeat", &repeat_main)] {
                let result = check(path.to_str().unwrap(), Some(config));
                assert!(result.is_ok(), "{label} {fixture}: {result:?}");
            }
        }
        if host_cc {
            for (fixture, path) in [("cross", &cross_main), ("repeat", &repeat_main)] {
                let result = check(path.to_str().unwrap(), Some(&cc));
                assert!(result.is_ok(), "host cc {fixture}: {result:?}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_macro_argument_prescan_matches_cc() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-argument-prescan-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let direct = concat!(
            "#define PAIR(x) x,x\n",
            "PAIR(__COUNTER__)\n",
            "__COUNTER__\n",
        );
        let mixed = concat!(
            "#define PAIR(x) x,x\n",
            "#define PAIR_STR(x) x #x x\n",
            "#define PAIR_PASTE(x) x ## _tail, x, #x, x\n",
            "#define FIRST(x) #x x\n",
            "#define PASTE_FIRST(x) x ## _p, x\n",
            "#define VAR(...) __VA_ARGS__, __VA_ARGS__\n",
            "#define VSTR(...) __VA_ARGS__ #__VA_ARGS__ __VA_ARGS__\n",
            "#define ID(x) x\n",
            "#define TWICE(x) x x\n",
            "#define UNUSED(x) 42\n",
            "#define STR(x) #x\n",
            "#define CAT(a,b) a##b\n",
            "PAIR_STR(__COUNTER__)\n",
            "PAIR_PASTE(__COUNTER__)\n",
            "FIRST(__COUNTER__)\n",
            "PASTE_FIRST(__COUNTER__)\n",
            "VAR(__COUNTER__)\n",
            "VSTR(__COUNTER__)\n",
            "PAIR(ID(__COUNTER__))\n",
            "PAIR(TWICE(__COUNTER__))\n",
            "ID(__COUNTER__)\n",
            "UNUSED(__COUNTER__)\n",
            "STR(__COUNTER__)\n",
            "CAT(__COUNTER__,x)\n",
            "__COUNTER__\n",
        );
        let expected_mixed = concat!(
            "0\"__COUNTER__\"0",
            "__COUNTER___tail,1,\"__COUNTER__\",1",
            "\"__COUNTER__\"2",
            "__COUNTER___p,3",
            "4,4",
            "5\"__COUNTER__\"5",
            "6,6",
            "77,77",
            "8",
            "42",
            "\"__COUNTER__\"",
            "__COUNTER__x",
            "9",
        );
        let batch = preprocess::Config {
            executable: "internal".into(),
            args: vec!["-E".into(), "-nostdinc".into()],
        };
        let cc = preprocess::Config {
            executable: "cc".into(),
            args: vec!["-E".into(), "-P".into(), "-nostdinc".into(), "-std=gnu11".into()],
        };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        let compact = |text: &str| -> String {
            text.lines()
                .filter(|line| !line.trim_start().starts_with("# "))
                .flat_map(str::chars)
                .filter(|ch| !ch.is_whitespace())
                .collect()
        };
        for (name, source, expected) in [
            ("direct.c", direct, "0,01"),
            ("mixed.c", mixed, expected_mixed),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, source).unwrap();
            let output = preprocess::file(&path, &batch).expect("batch internal preprocessing");
            assert_eq!(compact(&output), expected, "internal batch {name}: {output}");
            let streamed: Vec<_> = preprocess::internal_rcc::stream::start(&path, &batch.args)
                .expect("start internal stream")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect internal stream");
            let streamed: String = streamed.iter().map(|token| token.spelling.as_ref()).collect();
            assert_eq!(streamed, expected, "internal stream {name}");
            if host_cc {
                let cc_output = preprocess::file(&path, &cc).expect("host cc preprocessing");
                assert_eq!(compact(&cc_output), expected, "host cc {name}: {cc_output}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_materialized_markers_and_line_mapping_match_cc() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-materialized-markers-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let dense = dir.join("dense.c");
        let mut dense_source = String::new();
        for i in 0..200 {
            dense_source.push_str(&format!("int item_{i};\n"));
        }
        std::fs::write(&dense, dense_source).unwrap();
        let header = dir.join("marker_header.h");
        std::fs::write(
            &header,
            "#ifndef MARKER_HEADER_H\n#define MARKER_HEADER_H\nint from_header;\n#endif\n",
        ).unwrap();
        let included = dir.join("included.c");
        std::fs::write(&included, "#include \"marker_header.h\"\n\nint after;\n").unwrap();
        let broken = dir.join("broken_lines.c");
        let mut broken_source = String::new();
        for i in 0..120 {
            broken_source.push_str(&format!("int ok_{i};\n"));
        }
        broken_source.push_str("int broken = ;\n");
        std::fs::write(&broken, broken_source).unwrap();

        let args = vec![OsString::from("-E"), OsString::from("-nostdinc")];
        let batch = preprocess::Config { executable: "internal".into(), args: args.clone() };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(), args: args.clone(),
        };
        let cc = preprocess::Config { executable: "cc".into(), args: args.clone() };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        let marker_count = |text: &str| -> usize {
            text.lines().filter(|line| {
                let Some(rest) = line.trim_start().strip_prefix("# ") else { return false };
                let mut parts = rest.splitn(2, ' ');
                let Some(line_no) = parts.next().and_then(|value| value.parse::<u32>().ok())
                else { return false };
                let Some(rest) = parts.next() else { return false };
                line_no > 0
                    && rest.starts_with('"')
                    && !rest.starts_with("\"<built-in>\"")
                    && !rest.starts_with("\"<command-line>\"")
            }).count()
        };
        let dense_output = preprocess::file(&dense, &batch).expect("dense materialized output");
        assert_eq!(marker_count(&dense_output), 1, "dense markers: {dense_output}");
        let dense_path = dense.to_string_lossy();
        assert_eq!(
            dense_output.matches(dense_path.as_ref()).count(),
            1,
            "filename repeated in dense output: {dense_output}"
        );
        let dense_map = preprocess::source_map::SourceMap::from_preprocessed(
            &dense_output, dense.to_str().unwrap(),
        );
        for (needle, line) in [("item_0", 1), ("item_99", 100), ("item_199", 200)] {
            let offset = dense_output.find(needle).expect("dense token");
            assert_eq!(dense_map.origin(offset).line, line, "{needle}");
        }
        let included_output = preprocess::file(&included, &batch).expect("include output");
        assert_eq!(marker_count(&included_output), 3, "{included_output}");
        let included_map = preprocess::source_map::SourceMap::from_preprocessed(
            &included_output, included.to_str().unwrap(),
        );
        let header_origin = included_map.origin(
            included_output.find("from_header").expect("header token"),
        );
        assert!(header_origin.file.ends_with("marker_header.h"), "{header_origin:?}");
        assert_eq!(header_origin.line, 3);
        let after_origin = included_map.origin(
            included_output.find("int after").expect("after token"),
        );
        assert!(after_origin.file.ends_with("included.c"), "{after_origin:?}");
        assert_eq!(after_origin.line, 3);

        if host_cc {
            for (path, internal_output, expected_markers) in [
                (&dense, &dense_output, 1usize),
                (&included, &included_output, 3usize),
            ] {
                let cc_output = preprocess::file(path, &cc).expect("host cc output");
                assert_eq!(
                    marker_count(internal_output),
                    marker_count(&cc_output),
                    "marker count mismatch for {}: internal:\n{internal_output}\nGCC:\n{cc_output}",
                    path.display()
                );
                assert_eq!(marker_count(&cc_output), expected_markers);
            }
        }
        for (label, config) in [("internal", &batch), ("internal-stream", &streamed)] {
            let error = check(broken.to_str().unwrap(), Some(config))
                .expect_err("broken line must fail CLI check");
            assert!(error.contains("broken_lines.c:121:"), "{label}: {error}");
            assert!(check(dense.to_str().unwrap(), Some(config)).is_ok(), "{label} dense");
            assert!(check(included.to_str().unwrap(), Some(config)).is_ok(), "{label} include");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_malformed_macro_invocations_fail_like_cc() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-malformed-invocations-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let wrong_arity = dir.join("wrong_arity.c");
        std::fs::write(
            &wrong_arity,
            "#define INC(x) ((x)+1)\n\
             int INC;\n\
             int read_value(void) { return INC(1,2); }\n",
        ).unwrap();
        let unclosed = dir.join("unclosed.c");
        std::fs::write(
            &unclosed,
            "#define F(x) x\nint F;\nint read_value(void) { return F(1",
        ).unwrap();
        let bad_commas = dir.join("bad_commas.c");
        std::fs::write(
            &bad_commas,
            "#define F(a,b) 0\nint F;\nint a(void) { return F(1,2,3); }\n",
        ).unwrap();
        let bad_zero = dir.join("bad_zero.c");
        std::fs::write(
            &bad_zero,
            "#define F() 0\nint F;\nint a(void) { return F(,); }\n",
        ).unwrap();
        let valid_edges = dir.join("valid_edges.c");
        std::fs::write(
            &valid_edges,
            concat!(
                "#define EMPTY(x) 1\n",
                "#define JOIN(a,b) a b\n",
                "#define ZERO() 17\n",
                "#define VAR(...) 8\n",
                "int g JOIN(,);\n",
                "int a = EMPTY();\n",
                "int b = EMPTY(/**/);\n",
                "int c = ZERO();\n",
                "int d = ZERO( );\n",
                "int e = JOIN(,2);\n",
                "int f = JOIN(1,);\n",
                "int h = VAR();\n",
                "int i = VAR(1,2,3);\n",
                "int j = VAR(,);\n",
            ),
        ).unwrap();

        let args = vec![OsString::from("-E"), OsString::from("-nostdinc")];
        let internal = preprocess::Config { executable: "internal".into(), args: args.clone() };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(), args: args.clone(),
        };
        let cc = preprocess::Config {
            executable: "cc".into(),
            args: vec![
                OsString::from("-E"),
                OsString::from("-std=c11"),
                OsString::from("-pedantic-errors"),
            ],
        };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        for (label, config) in [("internal", &internal), ("internal-stream", &streamed)] {
            let error = check(wrong_arity.to_str().unwrap(), Some(config))
                .expect_err("wrong arity must fail CLI check");
            assert!(error.contains("argument slots"), "{label} wrong arity: {error}");
            let error = check(unclosed.to_str().unwrap(), Some(config))
                .expect_err("unterminated invocation must fail CLI check");
            assert!(error.contains("unterminated macro invocation"), "{label} unclosed: {error}");
            for (name, path) in [("bad_commas", &bad_commas), ("bad_zero", &bad_zero)] {
                let error = check(path.to_str().unwrap(), Some(config))
                    .expect_err("bad comma/zero-arity invocation must fail CLI check");
                assert!(error.contains("argument slots"), "{label} {name}: {error}");
            }
            let result = check(valid_edges.to_str().unwrap(), Some(config));
            assert!(result.is_ok(), "{label} valid edges: {result:?}");
        }
        if host_cc {
            for (name, path) in [
                ("wrong_arity", &wrong_arity),
                ("unclosed", &unclosed),
                ("bad_commas", &bad_commas),
                ("bad_zero", &bad_zero),
            ] {
                let result = preprocess::file(path, &cc);
                assert!(result.is_err(), "host cc accepted malformed invocation {name}: {result:?}");
            }
            assert!(preprocess::file(&valid_edges, &cc).is_ok());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_line_filename_escapes_preserve_file_builtin_and_diagnostics() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-line-escapes-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("escaped.c");
        std::fs::write(&root, r#"#line 10 "a\\b.h"
const char *path = __FILE__;
#line 12 "a\"b.h"
const char *quoted = __FILE__;
#line 14 "tail\""
const char *tail = __FILE__;
"#).unwrap();
        let batch = preprocess::Config {
            executable: "internal".into(),
            args: vec!["-E".into(), "-nostdinc".into()],
        };
        let stream = preprocess::Config {
            executable: "internal-stream".into(),
            args: batch.args.clone(),
        };
        let output = preprocess::file(&root, &batch).expect("batch internal preprocessing");
        for expected in ["\"a\\\\b.h\"", "\"a\\\"b.h\"", "\"tail\\\"\""] {
            assert!(output.contains(expected), "missing CLI literal {expected:?} in {output}");
        }
        let streamed: Vec<_> = preprocess::internal_rcc::stream::start(&root, &batch.args)
            .expect("start CLI stream")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect CLI stream");
        for expected in ["\"a\\\\b.h\"", "\"a\\\"b.h\"", "\"tail\\\"\""] {
            assert!(
                streamed.iter().any(|token| token.spelling.as_ref() == expected),
                "missing streaming CLI token {expected:?}"
            );
        }

        std::fs::write(&root, r#"#line 10 "a\\b.h"
int bad = ;
"#).unwrap();
        for (label, config) in [("internal", &batch), ("internal-stream", &stream)] {
            let error = check(root.to_str().unwrap(), Some(config)).unwrap_err();
            assert!(error.contains("a\\b.h:10:"), "{label}: {error}");
            assert!(!error.contains("a\\\\b.h"), "{label} double-escaped path: {error}");
        }
        std::fs::write(&root, r#"#line 12 "a\"b.h"
int bad = ;
"#).unwrap();
        for (label, config) in [("internal", &batch), ("internal-stream", &stream)] {
            let error = check(root.to_str().unwrap(), Some(config)).unwrap_err();
            assert!(error.contains("a\"b.h:12:"), "{label}: {error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_multiline_stringify_whitespace_matches_gcc_in_batch_and_stream() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-cli-stringify-newline-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("stringify.c");
        std::fs::write(&root, r#"#define STR(x) #x
#define WRAP(x) STR(x)
#define ID(x) x
#define EMPTY
const char *unindented = STR(alpha
beta);
const char *indented = STR(alpha
   beta);
const char *multiple = STR(alpha


   beta);
const char *spliced = STR(alpha\
beta);
const char *splice_space = STR(alpha\
 beta);
const char *punct_after = STR(alpha
+beta);
const char *punct_before = STR(alpha+
beta);
const char *paren_lead = STR((
alpha));
const char *wrapped = WRAP(alpha
ID(beta));
const char *wrapped_indent = WRAP(alpha
    ID(beta));
const char *wrapped_empty = WRAP(alpha
EMPTY+beta);
const char *trailing_empty = WRAP(alpha
EMPTY+);
const char *leading_nl = STR(
alpha);
const char *trailing_nl = STR(alpha
);
const char *wrapped_space_arg = WRAP(alpha
ID( beta));
"#).unwrap();
        let expected = [
            "\"alpha beta\"",
            "\"alpha beta\"",
            "\"alpha beta\"",
            "\"alphabeta\"",
            "\"alpha beta\"",
            "\"alpha +beta\"",
            "\"alpha+ beta\"",
            "\"( alpha)\"",
            "\"alpha beta\"",
            "\"alpha beta\"",
            "\"alpha +beta\"",
            "\"alpha +\"",
            "\"alpha\"",
            "\"alpha\"",
            "\"alpha beta\"",
        ];
        let batch = preprocess::Config {
            executable: "internal".into(),
            args: vec!["-E".into(), "-nostdinc".into()],
        };
        let stream = preprocess::Config {
            executable: "internal-stream".into(),
            args: batch.args.clone(),
        };
        let output = preprocess::file(&root, &batch).expect("batch internal preprocessing");
        for literal in [
            "\"alpha beta\"", "\"alphabeta\"", "\"alpha +beta\"", "\"alpha+ beta\"",
            "\"( alpha)\"", "\"alpha +\"", "\"alpha\"",
        ] {
            let occurrences = expected.iter().filter(|item| **item == literal).count();
            assert_eq!(output.matches(literal).count(), occurrences, "{literal} in {output}");
        }
        let streamed: Vec<_> = preprocess::internal_rcc::stream::start(&root, &batch.args)
            .expect("start CLI stream")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect CLI stream");
        let literals: Vec<&str> = streamed.iter()
            .map(|token| token.spelling.as_ref())
            .filter(|spelling| spelling.starts_with('"'))
            .collect();
        assert_eq!(literals.as_slice(), &expected[..]);
        for (label, config) in [("internal", &batch), ("internal-stream", &stream)] {
            check(root.to_str().unwrap(), Some(config))
                .unwrap_or_else(|error| panic!("{label} check failed: {error}"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn line_marker_path_does_not_shadow_real_header_across_cpp_modes() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-line-include-shadow-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let header = dir.join("decl.h");
        std::fs::write(&header,
            "#ifndef DECL_H\n#define DECL_H\nint declaration_from_real_header(void);\n#endif\n"
        ).unwrap();
        let p = header.to_string_lossy();
        let sources = [
            ("before", format!(
                "#line 7 \"{p}\"\n#include \"{p}\"\n#include \"{p}\"\n\
                 int main(void) {{ return declaration_from_real_header(); }}\n"
            )),
            ("after", format!(
                "#include \"{p}\"\n#line 20 \"{p}\"\n#undef DECL_H\n#include \"{p}\"\n\
                 int main(void) {{ return declaration_from_real_header(); }}\n"
            )),
        ];
        let internal = preprocess::Config {
            executable: "internal".into(), args: vec!["-E".into(), "-nostdinc".into()],
        };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(), args: internal.args.clone(),
        };
        let cc = preprocess::Config {
            executable: "cc".into(), args: vec!["-E".into(), "-nostdinc".into()],
        };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        for (label, source) in sources {
            let root = dir.join(format!("{label}.c"));
            std::fs::write(&root, source).unwrap();
            let path = root.to_str().unwrap();
            let result = check(path, Some(&internal));
            assert!(result.is_ok(), "{label} internal: {result:?}");
            let result = check(path, Some(&streamed));
            assert!(result.is_ok(), "{label} internal-stream: {result:?}");
            if host_cc {
                let result = check(path, Some(&cc));
                assert!(result.is_ok(), "{label} host cc: {result:?}");
            }
        }

        let unterminated = dir.join("unterminated.h");
        std::fs::write(&unterminated,
            "#ifndef UNTERMINATED_H\n#define UNTERMINATED_H\nint from_unterminated_guard;\n"
        ).unwrap();
        let u = unterminated.to_string_lossy();
        let root = dir.join("unterminated.c");
        std::fs::write(&root, format!("#line 7 \"{u}\"\n#include \"{u}\"\n")).unwrap();
        let path = root.to_str().unwrap();
        for (label, config) in [("internal", &internal), ("internal-stream", &streamed)] {
            let error = check(path, Some(config)).unwrap_err();
            assert!(error.contains("missing `#endif`"), "{label}: {error}");
            assert!(error.contains("unterminated.h:1"), "{label}: {error}");
        }
        if host_cc {
            let error = check(path, Some(&cc)).unwrap_err();
            assert!(error.contains("unterminated"), "host cc: {error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn line_state_does_not_leak_between_unguarded_header_inclusions() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-line-state-leak-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("repeat_check.h"), concat!(
            "#ifdef MAP_LINES\n",
            "#line 1000\n",
            "#endif\n",
            "#if defined(MAP_LINES)\n",
            "#if __LINE__ != 1002\n",
            "#error wrong mapped line\n",
            "#endif\n",
            "#else\n",
            "#if __LINE__ != 9\n",
            "#error leaked line state\n",
            "#endif\n",
            "#endif\n",
        )).unwrap();
        let repeat = dir.join("repeat.c");
        std::fs::write(&repeat,
            "#define MAP_LINES\n#include \"repeat_check.h\"\n\
             #undef MAP_LINES\n#include \"repeat_check.h\"\nint ok;\n"
        ).unwrap();
        let diag_header = dir.join("diag.h");
        std::fs::write(&diag_header, concat!(
            "#ifdef MAP_LINES\n",
            "#line 100 \"generated.h\"\n",
            "#endif\n",
            "#line 200\n",
            "#if defined(MAP_LINES)\n",
            "extern int ok_first;\n",
            "#else\n",
            "#error leaked_file\n",
            "#endif\n",
        )).unwrap();
        let diag = dir.join("diag.c");
        std::fs::write(&diag,
            "#define MAP_LINES\n#include \"diag.h\"\n\
             #undef MAP_LINES\n#include \"diag.h\"\n"
        ).unwrap();

        let args = vec![
            OsString::from("-E"), OsString::from("-nostdinc"),
            OsString::from(format!("-I{}", dir.display())),
        ];
        let internal = preprocess::Config { executable: "internal".into(), args: args.clone() };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(), args: args.clone(),
        };
        let cc = preprocess::Config { executable: "cc".into(), args };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        for (label, config) in [("internal", &internal), ("internal-stream", &streamed)] {
            let result = check(repeat.to_str().unwrap(), Some(config));
            assert!(result.is_ok(), "{label} line state: {result:?}");
            let error = check(diag.to_str().unwrap(), Some(config)).unwrap_err();
            assert!(error.contains("diag.h:203"), "{label}: {error}");
            assert!(!error.contains("generated.h"), "{label}: {error}");
        }
        if host_cc {
            assert!(check(repeat.to_str().unwrap(), Some(&cc)).is_ok());
            let error = check(diag.to_str().unwrap(), Some(&cc)).unwrap_err();
            assert!(error.contains("diag.h:203"), "host cc: {error}");
            assert!(!error.contains("generated.h"), "host cc: {error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cli_checks_types_and_maps_semantic_locations() {
        let unique = format!("mini-c-sema-check-{}.c", std::process::id());
        let path = std::env::temp_dir().join(unique);
        std::fs::write(&path, "int f(void) {\n return unknown;\n}\n").unwrap();
        let error = check(path.to_str().unwrap(), None).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(error.contains("undeclared identifier"), "{error}");
        assert!(error.contains(".c:"), "{error}");
    }

    #[test]
    fn raw_scanner_rejects_overlapping_comment_opener_and_closer() {
        let unique = format!("mini-c-comment-overlap-{}.c", std::process::id());
        let path = std::env::temp_dir().join(unique);
        std::fs::write(&path, "/*/ not C at all; */ /**/ int actual;\n").unwrap();
        let result = check(path.to_str().unwrap(), None);
        assert!(result.is_ok(), "{result:?}");

        std::fs::write(&path, "int before;\n/*/ int actual;\n").unwrap();
        let error = check(path.to_str().unwrap(), None).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(error.contains("2:1: error: unterminated block comment"), "{error}");
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn cli_builds_preprocessor_source_map_only_for_diagnostics() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-lazy-source-map-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let valid = dir.join("dense_valid.c");
        let mut dense = String::new();
        for i in 0..20_000 {
            dense.push_str(&format!("int v{i};\n"));
        }
        std::fs::write(&valid, dense).unwrap();
        let invalid = dir.join("invalid.c");
        std::fs::write(&invalid, "int bad(void) { return missing; }\n").unwrap();
        let recovering = dir.join("recovering.c");
        std::fs::write(&recovering, "int a = ;\nint b = ;\n").unwrap();

        let args = vec![OsString::from("-E"), OsString::from("-nostdinc")];
        let internal = preprocess::Config { executable: "internal".into(), args: args.clone() };
        let raw_valid = dir.join("raw_valid.c");
        std::fs::write(&raw_valid, "int raw_ok;\n").unwrap();

        reset_source_map_builds();
        assert!(check(valid.to_str().unwrap(), Some(&internal)).is_ok());
        assert_eq!(source_map_builds(), 0, "valid CPP check must not build a SourceMap");

        reset_source_map_builds();
        assert!(check_recovering(valid.to_str().unwrap(), Some(&internal), 4).is_ok());
        assert_eq!(source_map_builds(), 0, "valid recovery check must not build a SourceMap");

        reset_source_map_builds();
        assert!(check(raw_valid.to_str().unwrap(), None).is_ok());
        assert_eq!(source_map_builds(), 0, "raw mode has no preprocessor SourceMap");

        reset_source_map_builds();
        let error = check(invalid.to_str().unwrap(), Some(&internal))
            .expect_err("missing identifier must fail");
        assert!(error.contains("missing"), "{error}");
        assert_eq!(source_map_builds(), 1, "diagnostic path builds the map once");

        reset_source_map_builds();
        let error = check_recovering(invalid.to_str().unwrap(), Some(&internal), 4)
            .expect_err("recovering diagnostics must fail");
        assert!(error.contains("missing"), "{error}");
        assert_eq!(source_map_builds(), 1, "recovery builds one shared map");

        reset_source_map_builds();
        let error = check_recovering(recovering.to_str().unwrap(), Some(&internal), 4)
            .expect_err("multiple diagnostics must fail");
        assert!(error.contains("error"), "{error}");
        assert_eq!(source_map_builds(), 1, "multiple diagnostics share one map");

        let cc = preprocess::Config { executable: "cc".into(), args };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        if host_cc {
            reset_source_map_builds();
            assert!(check(valid.to_str().unwrap(), Some(&cc)).is_ok());
            assert_eq!(source_map_builds(), 0, "valid external CPP check must not build a SourceMap");

            reset_source_map_builds();
            let error = check(invalid.to_str().unwrap(), Some(&cc))
                .expect_err("missing identifier must fail via external CPP");
            assert!(error.contains("missing"), "{error}");
            assert_eq!(source_map_builds(), 1, "external diagnostic builds the map once");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn cli_large_record_member_lookup_preserves_errors_and_layout() {
        use std::time::{SystemTime, UNIX_EPOCH};
        const N: usize = 64;
        let dir = std::env::temp_dir().join(format!(
            "mini-c-member-lookup-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut fields = String::new();
        let mut designators = String::new();
        let mut reads = String::new();
        for i in 0..N {
            fields.push_str(&format!(" int f{i};"));
            designators.push_str(&format!(" .f{i} = {i},"));
            reads.push_str(&format!(" total += p->f{i};"));
        }
        let source = format!(
            "struct Inner {{ int a; int b; }};\n\
             union Slot {{ int small; long wide; }};\n\
             struct Record {{\n\
                 const int tag;\n\
                 struct Inner inner;\n\
                 union Slot slot;\n\
                 volatile int observed;{fields}\n\
             }};\n\
             int sum(struct Record *p) {{\n\
                 int total = 0;\n\
                 total += p->tag;\n\
                 total += p->inner.a + p->inner.b;\n\
                 total += p->slot.small + p->observed;\n\
                 {reads}\n\
                 return total;\n\
             }}\n\
             struct Record global = {{\n\
                 .tag = 1, .inner = {{ 2, 3 }}, .slot = {{ 4 }}, .observed = 5,\n\
                 {designators}\n\
             }};\n"
        );
        let path = dir.join("large_record.c");
        std::fs::write(&path, &source).unwrap();
        let args: Vec<OsString> = ["-E", "-nostdinc"].into_iter().map(OsString::from).collect();
        let internal = preprocess::Config { executable: "internal".into(), args };
        assert!(check(path.to_str().unwrap(), None).is_ok(), "raw CLI large record");
        assert!(check(path.to_str().unwrap(), Some(&internal)).is_ok(), "internal CLI large record");

        let bad = dir.join("unknown_member.c");
        let bad_source = source.replace("total += p->f63;", "total += p->missing;");
        std::fs::write(&bad, bad_source).unwrap();
        for (label, config) in [("raw", None), ("internal", Some(&internal))] {
            let error = check(bad.to_str().unwrap(), config)
                .expect_err("large record unknown member must fail");
            assert!(error.contains("unknown struct member 'missing'"), "{label}: {error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn cli_include_next_subdirectory_origin_matches_cc() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-include-next-cli-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let a = dir.join("a");
        let b = dir.join("b");
        let src = dir.join("src");
        let quoted = dir.join("quoted");
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::create_dir_all(src.join("q").join("sub")).unwrap();
        std::fs::create_dir_all(&quoted).unwrap();

        std::fs::write(
            a.join("sub").join("wrapper.h"),
            concat!(
                "#ifndef CLI_WRAPPER_H\n#define CLI_WRAPPER_H\n",
                "#if !__has_include_next(<next_only_b.h>)\n",
                "#error probe missed successor search root\n",
                "#endif\n",
                "#include_next <target.h>\n",
                "int from_cli_wrapper;\n#endif\n",
            ),
        ).unwrap();
        std::fs::write(a.join("target.h"), "int wrong_root = ;\n").unwrap();
        std::fs::write(b.join("target.h"), "int correct_next_root;\n").unwrap();
        std::fs::write(b.join("next_only_b.h"), "int next_only_b;\n").unwrap();
        let root = src.join("main.c");
        std::fs::write(
            &root,
            "#include <sub/wrapper.h>\n#include <sub/wrapper.h>\nint use(void) { return correct_next_root + from_cli_wrapper; }\n",
        ).unwrap();

        // Quoted wrapper found from the source directory: GCC starts
        // include_next at the first search path, not the wrapper directory.
        std::fs::write(
            src.join("q").join("sub").join("qwrap.h"),
            "#include_next \"q_target.h\"\nint from_quoted_wrapper;\n",
        ).unwrap();
        std::fs::write(
            src.join("q").join("sub").join("q_target.h"),
            "int wrong_local_target = ;\n",
        ).unwrap();
        std::fs::write(a.join("q_target.h"), "int first_root_target;\n").unwrap();
        std::fs::write(b.join("q_target.h"), "int wrong_second_target = ;\n").unwrap();
        let quoted_root = quoted.join("main.c");
        std::fs::write(
            &quoted_root,
            "#include \"../src/q/sub/qwrap.h\"\nint use_q(void) { return first_root_target + from_quoted_wrapper; }\n",
        ).unwrap();

        let args_for = |include_dirs: &[&std::path::Path]| -> Vec<OsString> {
            let mut args = vec![OsString::from("-E"), OsString::from("-nostdinc")];
            for include_dir in include_dirs {
                args.push(OsString::from(format!("-I{}", include_dir.display())));
            }
            args
        };
        let batch = preprocess::Config {
            executable: "internal".into(),
            args: args_for(&[&a, &b]),
        };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(),
            args: batch.args.clone(),
        };
        let cc = preprocess::Config { executable: "cc".into(), args: batch.args.clone() };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();
        for (path, label) in [(&root, "subdir"), (&quoted_root, "quoted")] {
            for (mode, config) in [("internal", &batch), ("internal-stream", &streamed)] {
                let result = check(path.to_str().unwrap(), Some(config));
                assert!(result.is_ok(), "{label} {mode}: {result:?}");
            }
            if host_cc {
                let result = check(path.to_str().unwrap(), Some(&cc));
                assert!(result.is_ok(), "{label} host cc: {result:?}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn raw_and_internal_cpp_unterminated_comments_fail_like_cc() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-comment-diagnostics-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root_unterminated = dir.join("unterminated.c");
        std::fs::write(&root_unterminated, "int valid; /* never closed").unwrap();
        let root_newline = dir.join("unterminated_newline.c");
        std::fs::write(&root_newline, "int valid; /* never closed\n").unwrap();
        let nested_unterminated = dir.join("nested_unterminated.c");
        std::fs::write(&nested_unterminated, "int valid; /* a /* b").unwrap();
        let header = dir.join("unterminated.h");
        std::fs::write(&header, "int header_valid; /* never closed").unwrap();
        let include = dir.join("include_unterminated.c");
        std::fs::write(&include, "#include \"unterminated.h\"\nint after;\n").unwrap();

        let args: Vec<_> = ["-E", "-nostdinc"].into_iter().map(OsString::from).collect();
        let batch = preprocess::Config { executable: "internal".into(), args: args.clone() };
        let streamed = preprocess::Config {
            executable: "internal-stream".into(), args: args.clone(),
        };
        let cc = preprocess::Config {
            executable: "cc".into(),
            args: vec![
                OsString::from("-E"),
                OsString::from("-std=c11"),
                OsString::from("-pedantic-errors"),
                OsString::from("-nostdinc"),
            ],
        };
        let host_cc = std::process::Command::new(&cc.executable)
            .arg("--version").output().is_ok();

        for (path, expected_file, column) in [
            (&root_unterminated, &root_unterminated, 12),
            (&root_newline, &root_newline, 12),
            (&nested_unterminated, &nested_unterminated, 12),
            (&header, &header, 19),
        ] {
            let location = format!("{}:1:{column}:", expected_file.display());
            for (label, config) in [
                ("raw", None),
                ("internal", Some(&batch)),
                ("internal-stream", Some(&streamed)),
            ] {
                let error = check(path.to_str().unwrap(), config)
                    .expect_err("unterminated comment must fail CLI check");
                assert!(error.contains(&location), "{label} {}: {error}", path.display());
                assert!(error.contains("unterminated block comment"), "{label} {error}");
            }
            if host_cc {
                let error = check(path.to_str().unwrap(), Some(&cc))
                    .expect_err("host cc must reject unterminated comment");
                assert!(error.contains(&location), "host cc: {error}");
                assert!(error.contains("unterminated comment"), "host cc: {error}");
            }
        }

        for (label, config) in [("internal", &batch), ("internal-stream", &streamed)] {
            let error = check(include.to_str().unwrap(), Some(config))
                .expect_err("unterminated header comment must fail CLI check");
            assert!(error.contains(&format!("{}:1:19:", header.display())), "{label}: {error}");
            assert!(error.contains("unterminated block comment"), "{label}: {error}");
        }
        assert!(check(include.to_str().unwrap(), None).is_ok(), "raw mode does not expand includes");
        if host_cc {
            let error = check(include.to_str().unwrap(), Some(&cc))
                .expect_err("host cc must reject unterminated header comment");
            assert!(error.contains(&format!("{}:1:19:", header.display())), "host cc: {error}");
            assert!(error.contains("unterminated comment"), "host cc: {error}");
        }

        for (name, source) in [
            ("closed_newline.c", "int valid; /* closed */\n"),
            ("closed_eof.c", "int valid; /* closed */"),
            ("line_eof.c", "int valid; // trailing"),
            ("empty_comment.c", "int valid; /**/"),
            ("nested_opener.c", "int valid; /* harmless marker: /* text */\n"),
            ("nested_opener_eof.c", "int valid; /* harmless marker: /* text */"),
            ("leading.c", "/* leading */ int valid;\n"),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, source).unwrap();
            for (label, config) in [
                ("raw", None),
                ("internal", Some(&batch)),
                ("internal-stream", Some(&streamed)),
            ] {
                let result = check(path.to_str().unwrap(), config);
                assert!(result.is_ok(), "{label} {name}: {result:?}");
            }
            let internal = preprocess::file(&path, &batch).expect("batch valid comment");
            assert!(internal.contains("int valid"), "{name}: {internal}");
            if host_cc {
                let output = preprocess::file(&path, &cc)
                    .unwrap_or_else(|error| panic!("host cc rejected {name}: {error}"));
                assert!(output.contains("int valid"), "{name}: {output}");
                assert!(check(path.to_str().unwrap(), Some(&cc)).is_ok(), "{name}");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cli_accepts_typed_valid_functions() {
        let unique = format!("mini-c-sema-valid-{}.c", std::process::id());
        let path = std::env::temp_dir().join(unique);
        std::fs::write(&path, "typedef unsigned int Value;\nValue g = 2;\nint twice(int x) { return x + x; }\n").unwrap();
        let result = check(path.to_str().unwrap(), None);
        std::fs::remove_file(&path).unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn cli_accepts_enum_tag_and_atomic_casts_like_typedefs() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-enum-casts-{}.c", std::process::id(),
        ));
        std::fs::write(&path, concat!(
            "enum E { A = 0, B = 1 }; typedef enum E E;\n",
            "enum E via_tag(int i) { return (enum E)i; }\n",
            "enum E via_alias(int i) { return (E)i; }\n",
            "typedef _Atomic int AI;\n",
            "int atomic_tag(int i) { return (_Atomic(int))i; }\n",
            "int atomic_alias(int i) { return (AI)i; }\n"
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        std::fs::remove_file(&path).unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn cli_rejects_qualified_atomic_typedef_operand() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-atomic-qualified-{}.c", std::process::id(),
        ));
        for source in [
            "typedef const int CI;\n_Atomic(CI) bad;\n",
            "typedef volatile int VI;\n_Atomic(VI) bad;\n",
            "_Atomic(const int) bad;\n",
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(
                error.contains("_Atomic applied to a qualified type"),
                "{source}: {error}"
            );
        }
        std::fs::write(&path, concat!(
            "typedef int I;\n",
            "typedef _Atomic int AI;\n",
            "_Atomic(I) ok;\n",
            "const _Atomic(int) ok_const;\n",
            "_Atomic(int) const ok_trailing_const;\n",
            "AI ok_typedef;\n",
        )).unwrap();
        let result = check(path.to_str().unwrap(), None);
        std::fs::remove_file(path).unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn cli_prototype_tag_scopes_reject_conflicting_and_accept_visible_tags() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-prototype-tags-{}.c", std::process::id(),
        ));
        let cases = [
            ("int f(struct Hidden *);\nint f(struct Hidden *);\n", Some(":2:5:")),
            ("struct Hidden;\nint f(struct Hidden *);\nint f(struct Hidden *);\n", None),
            ("int f(struct Same *, struct Same *);\n", None),
            ("int f(struct C *p) { return 0; }\nint g(union C *p);\n", None),
            (
                "int f(struct D *p) { return 0; }\nint f(struct D *p);\n",
                Some("conflicting declaration"),
            ),
        ];
        for (source, expected) in cases {
            std::fs::write(&path, source).unwrap();
            let result = check(path.to_str().unwrap(), None);
            match expected {
                Some(fragment) => {
                    let error = result.unwrap_err();
                    assert!(error.contains(fragment), "{source}: {error}");
                    assert!(error.contains("conflicting declaration of 'f'"), "{source}: {error}");
                }
                None => assert!(result.is_ok(), "{source}: {result:?}"),
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cli_for_initializer_uses_declaration_grammar_and_rejects_invalid_storage() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-for-init-{}.c", std::process::id(),
        ));
        let valid = concat!(
            "typedef int T;\n",
            "int f(void) {\n",
            "    int total = 0;\n",
            "    for (short i = 0; i < 2; ++i) total += i;\n",
            "    for (double x = 1.0; x > 0.0; x -= 0.5) total += 1;\n",
            "    for (int i = 0, j = 2; i < j; ++i, --j) total += j;\n",
            "    for (T *p = 0, *q = 0; p == q; ++p) total += 1;\n",
            "    return total;\n",
            "}\n",
        );
        std::fs::write(&path, valid).unwrap();
        let result = check(path.to_str().unwrap(), None);
        assert!(result.is_ok(), "valid for initializer: {result:?}");
        for (source, expected) in [
            ("int f(void){ for (static int i=0; i<2; ++i) {} return 0; }",
             "static variable 'i' in for-loop initializer"),
            ("int f(void){ for (extern int i; i<2; ++i) {} return 0; }",
             "extern variable 'i' in for-loop initializer"),
            ("int f(void){ for (typedef int T; ; ) {} return 0; }",
             "for-loop initializer declaration cannot be a typedef"),
            ("int f(void){ for (struct New *p=0; ; ) {} return 0; }",
             "for-loop initializer declaration cannot declare a tag"),
            ("int f(void){ for (int i=0, j=1; i<j; ++i) {} return i; }",
             "undeclared identifier"),
        ] {
            std::fs::write(&path, source).unwrap();
            let error = check(path.to_str().unwrap(), None).unwrap_err();
            assert!(error.contains(expected), "{source}: {error}");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cli_rejects_missing_enum_cast_with_type_name_diagnostic() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-enum-cast-invalid-{}.c", std::process::id(),
        ));
        std::fs::write(&path,
            "int f(int i) { return (enum Missing)i; }\n").unwrap();
        let error = check(path.to_str().unwrap(), None).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(error.contains("unknown aggregate tag"), "{error}");
        assert!(!error.contains("unsupported cast type-name"), "{error}");
    }
    #[test]
    fn cli_uses_exact_declaration_name_columns() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-named-diagnostic-{}.c", std::process::id(),
        ));
        std::fs::write(&path, "int x;\nlong x;\n").unwrap();
        let filename = path.to_str().unwrap();
        let result = check_recovering(filename, None, 3).unwrap_err();
        assert!(result.contains(":2:6: error[T0103]"), "{result}");
        let result = check(filename, None).unwrap_err();
        assert!(result.contains(":2:6:"), "{result}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn recovery_accepts_warning_policy_and_preserves_error_status() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-recovery-warnings-{}.c", std::process::id()));
        let filename = path.to_str().unwrap();
        let mut policy = WarningPolicy::default();
        policy.apply_flag("-Wall").unwrap();
        policy.apply_flag("-Werror").unwrap();
        std::fs::write(&path, "int f(void) { int unused = 1; return 0; }").unwrap();
        let result = check_recovering_mode(filename, None, 10, &policy, GnuExtensions::Enabled);
        assert!(result.unwrap_err().contains("warnings treated as errors"));
        std::fs::write(&path, "int broken = ; int f(void) { int unused = 1; return 0; }").unwrap();
        let result = check_recovering_mode(filename, None, 10, &policy, GnuExtensions::Enabled);
        assert!(result.unwrap_err().contains("error[S0102]"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn opt_in_multi_error_cli_reports_bounded_codes_and_locations() {
        let path = std::env::temp_dir().join(format!(
            "mini-c-multi-diagnostic-{}.c", std::process::id(),
        ));
        std::fs::write(
            &path,
            "int broken = ;\nint okay(void) { return 1; }\nint wrong(void) { return missing; }\nint next(void) { return unknown; }\n",
        ).unwrap();
        let filename = path.to_str().unwrap();
        let first_two = check_recovering(filename, None, 2).unwrap_err();
        assert!(first_two.contains("error[S0102]"), "{first_two}");
        assert!(first_two.contains("error[T0105]"), "{first_two}");
        assert!(!first_two.contains("unknown"), "{first_two}");
        assert_eq!(first_two.lines().filter(|line| line.contains(": error[")).count(), 2, "{first_two}");

        let options = parse_options(["check", "--max-errors=0", filename]
            .into_iter().map(str::to_owned)).unwrap();
        assert_eq!(options.max_errors, Some(usize::MAX));
        let all = check_recovering(filename, None, options.max_errors.unwrap()).unwrap_err();
        assert_eq!(all.lines().filter(|line| line.contains(": error[")).count(), 3, "{all}");
        assert!(all.contains("unknown"), "{all}");
        std::fs::remove_file(path).unwrap();
    }


    #[cfg(feature = "internal-cpp")]
    #[test]
    fn internal_cpp_reports_original_header_spelling_with_logical_line() {
        let dir = std::env::temp_dir().join(format!("mini-c-origin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.c");
        std::fs::write(dir.join("bad.h"), "#line 42 \"virtual.h\"\nint bad = ;\n").unwrap();
        std::fs::write(&root, "#include \"bad.h\"\n").unwrap();
        let config = preprocess::Config {
            executable: "internal".into(), args: vec!["-E".into(), "-nostdinc".into()],
        };
        let error = check(root.to_str().unwrap(), Some(&config)).unwrap_err();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(error.contains("virtual.h:42:11:"), "{error}");
        assert!(error.contains("int bad = ;"), "{error}");
        assert!(error.contains('^'), "{error}");
    }

    #[cfg(feature = "internal-cpp")]
    #[test]
    fn nested_macro_diagnostic_shows_both_invocations() {
        let path = std::env::temp_dir().join(format!("mini-c-nested-origin-{}.c", std::process::id()));
        std::fs::write(&path, "#define INNER ;\n#define OUTER INNER\nint x = OUTER;\n").unwrap();
        let config = preprocess::Config {
            executable: "internal".into(), args: vec!["-E".into(), "-nostdinc".into()],
        };
        let error = check(path.to_str().unwrap(), Some(&config)).unwrap_err();
        let streamed = check(path.to_str().unwrap(), Some(&preprocess::Config {
            executable: "internal-stream".into(), args: config.args.clone(),
        })).unwrap_err();
        std::fs::remove_file(path).unwrap();
        assert_eq!(error, streamed);
        let inner = error.find("in expansion of macro 'INNER'").expect(&error);
        let outer = error.find("in expansion of macro 'OUTER'").expect(&error);
        assert!(inner < outer, "{error}");
        assert!(error.contains("#define OUTER INNER"), "{error}");
        assert!(error.contains("int x = OUTER;"), "{error}");
    }

#[test]
fn global_warning_suppression_is_parsed_and_does_not_hide_errors() {
    let opts = parse_options(["check", "--cpp=none", "-w", "-Wall", "-Werror=unused-variable", "a.c"]
        .into_iter().map(str::to_owned)).unwrap();
    assert!(!opts.warnings.any_enabled());
    let path = std::env::temp_dir().join(format!("mini-c-suppress-all-{}.c", std::process::id()));
    std::fs::write(&path, "int f(void) { int unused = 0; return 1; }").unwrap();
    let result = check_with_policy(path.to_str().unwrap(), None, &opts.warnings);
    assert!(result.is_ok(), "{result:?}");
    std::fs::write(&path, "int f(void) { return missing; }").unwrap();
    let result = check_with_policy(path.to_str().unwrap(), None, &opts.warnings);
    std::fs::remove_file(&path).unwrap();
    assert!(result.is_err(), "{result:?}");
}

#[cfg(feature = "internal-cpp")]
#[test]
fn internal_diagnostic_pragmas_override_command_line_at_declaration_location() {
    let path = std::env::temp_dir().join(format!("mini-c-source-warning-{}.c", std::process::id()));
    let config = preprocess::Config { executable: "internal".into(), args: vec!["-E".into(), "-nostdinc".into()] };
    let mut policy = WarningPolicy::default();
    policy.apply_flag("-Werror=unused-variable").unwrap();
    std::fs::write(&path, r#"
#define IGNORE _Pragma("GCC diagnostic ignored \"-Wunused-variable\"")
int f(void) {
#pragma GCC diagnostic push
IGNORE int ignored = 0;
#pragma GCC diagnostic pop
return 1;
}
"#).unwrap();
    let result = check_with_policy(path.to_str().unwrap(), Some(&config), &policy);
    assert!(result.is_ok(), "{result:?}");
    std::fs::write(&path, r#"
int f(void) {
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int ignored = 0;
#pragma GCC diagnostic pop
int not_ignored = 0;
return 1;
}
"#).unwrap();
    let result = check_with_policy(path.to_str().unwrap(), Some(&config), &policy);
    assert!(result.unwrap_err().contains("warnings treated as errors"));
    std::fs::write(&path, r#"
#if 0
#pragma GCC diagnostic error "-Wunused-variable"
#endif
int f(void) { int unused = 0; return 1; }
"#).unwrap();
    let result = check_with_policy(path.to_str().unwrap(), Some(&config), &WarningPolicy::default());
    assert!(result.is_ok(), "{result:?}");
    std::fs::write(&path, r#"
#pragma GCC diagnostic error "-Wunused-variable"
int f(void) { int unused = 0; return 1; }
"#).unwrap();
    let result = check_with_policy(path.to_str().unwrap(), Some(&config), &WarningPolicy::default());
    std::fs::remove_file(path).unwrap();
    assert!(result.unwrap_err().contains("warnings treated as errors"));
}

#[cfg(feature = "internal-cpp")]
#[test]
fn pragma_events_preserve_order_within_expansion_and_across_repeated_includes() {
    use mini_c_syntax::{ast::Span, diag::{Diagnostic, ReportedDiagnostic}};
    let dir = std::env::temp_dir().join(format!("mini-c-pragma-order-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("main.c");
    std::fs::write(dir.join("set.h"), "#pragma GCC diagnostic ignored \"-Wunused-variable\"\n").unwrap();
    std::fs::write(&root, r#"
#pragma GCC diagnostic error "-Wunused-variable"
#pragma pack(1)
#define CHANGES struct first {int x;}; _Pragma("GCC diagnostic ignored \"-Wunused-variable\"") int middle; _Pragma("GCC diagnostic error \"-Wunused-variable\"") int last;
CHANGES
#include "set.h"
int header_first;
#pragma GCC diagnostic error "-Wunused-variable"
int between;
#include "set.h"
int header_second;
"#).unwrap();
    let config = preprocess::Config { executable: "internal".into(), args: vec!["-E".into(), "-nostdinc".into()] };
    let (source, _, policy) = preprocess::file_with_warning_policy(&root, &config).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    for (name, severity) in [
        ("first", Some(DiagnosticSeverity::Error)), ("middle", None),
        ("last", Some(DiagnosticSeverity::Error)), ("header_first", None),
        ("between", Some(DiagnosticSeverity::Error)), ("header_second", None),
    ] {
        // Search token spelling, not #line filenames or substrings of other identifiers.
        let offset = source.match_indices(name).find(|(i, _)| {
            source[..*i].chars().next_back().is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
                && source[*i + name.len()..].chars().next().is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
        }).expect(name).0;
        let report = ReportedDiagnostic::warning(Diagnostic::semantic(Span { lo: offset, hi: offset + name.len() }, name), "unused-variable");
        assert_eq!(policy.resolve(&WarningPolicy::default(), &report), severity, "{name}: {source}");
    }
}

#[test]
fn preserved_pragmas_work_in_preprocessed_and_external_cpp_modes() {
    let path = std::env::temp_dir().join(format!("mini-c-external-warning-{}.c", std::process::id()));
    let source = r#"
#pragma GCC diagnostic error "-Wunused-variable"
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int f(void) { int ignored = 0; return 1; }
#pragma GCC diagnostic pop
int g(void) { int diagnosed = 0; return 1; }
"#;
    std::fs::write(&path, source).unwrap();
    let base = WarningPolicy::default();
    let result = check_with_policy(path.to_str().unwrap(), None, &base);
    assert!(result.unwrap_err().contains("warnings treated as errors"));
    let config = preprocess::Config::default();
    // Host preprocessor is optional in standalone Rust test environments.
    if std::process::Command::new(&config.executable).arg("--version").output().is_ok() {
        let result = check_with_policy(path.to_str().unwrap(), Some(&config), &base);
        assert!(result.unwrap_err().contains("warnings treated as errors"));
        std::fs::write(&path, source.replace("int diagnosed = 0;", "")).unwrap();
        assert!(check_with_policy(path.to_str().unwrap(), Some(&config), &base).is_ok());
    }
    std::fs::write(&path, source.replace("int diagnosed = 0;", "")).unwrap();
    let result = check_with_policy(path.to_str().unwrap(), None, &base);
    std::fs::remove_file(path).unwrap();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn source_warning_pragmas_match_gcc_across_check_driver_modes() {
    let cases: &[(&str, &str, &[&str], bool)] = &[
        ("suppressed", r#"
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int f(void) { int unused; return 0; }
#pragma GCC diagnostic pop
"#, &["-Wall", "-Werror"], true),
        ("promoted", r#"
#pragma GCC diagnostic error "-Wunused-variable"
int f(void) { int unused; return 0; }
"#, &[], false),
        ("warning-only", r#"
#pragma GCC diagnostic warning "-Wunused-variable"
int f(void) { int unused; return 0; }
"#, &[], true),
        ("nested-error", r#"
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int a(void) { int a_unused; return 0; }
#pragma GCC diagnostic push
#pragma GCC diagnostic error "-Wunused-variable"
int b(void) { int b_unused; return 0; }
#pragma GCC diagnostic pop
int c(void) { int c_unused; return 0; }
#pragma GCC diagnostic pop
"#, &[], false),
        ("nested-pop-ok", r#"
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int a(void) { int a_unused; return 0; }
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int b(void) { int b_unused; return 0; }
#pragma GCC diagnostic pop
int c(void) { int c_unused; return 0; }
#pragma GCC diagnostic pop
"#, &["-Wall", "-Werror"], true),
        ("nested-pop-fail", r#"
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int a(void) { int a_unused; return 0; }
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wunused-variable"
int b(void) { int b_unused; return 0; }
#pragma GCC diagnostic pop
int c(void) { int c_unused; return 0; }
#pragma GCC diagnostic pop
int d(void) { int d_unused; return 0; }
"#, &["-Wall", "-Werror"], false),
        ("shadow-ignored", r#"
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wshadow"
int value;
int f(void) { int value = 2; return value; }
#pragma GCC diagnostic pop
"#, &["-Wshadow", "-Werror"], true),
        ("shadow-error", r#"
#pragma GCC diagnostic error "-Wshadow"
int value;
int f(void) { int value = 2; return value; }
"#, &[], false),
        ("divzero-error", r#"
#pragma GCC diagnostic error "-Wdiv-by-zero"
int f(void) { return 1 / 0; }
"#, &[], false),
        ("shift-error", r#"
#pragma GCC diagnostic error "-Wshift-count-overflow"
unsigned f(unsigned x) { return x << 32; }
"#, &[], false),
    ];
    let path = std::env::temp_dir().join(format!(
        "mini-c-source-pragma-parity-{}.c", std::process::id()));
    let p = path.to_str().unwrap();
    #[cfg(feature = "internal-cpp")]
    let internal = preprocess::Config {
        executable: "internal".into(),
        args: vec!["-E".into(), "-nostdinc".into()],
    };
    let external = preprocess::Config::default();
    let cc_available = std::process::Command::new("cc").arg("--version").output().is_ok();
    for (name, source, flags, accepted) in cases {
        std::fs::write(&path, source).unwrap();
        let mut policy = WarningPolicy::default();
        for flag in *flags { policy.apply_flag(flag).unwrap(); }
        let mut modes: Vec<(&str, Option<&preprocess::Config>)> =
            vec![("raw", None), ("external", cc_available.then_some(&external))];
        #[cfg(feature = "internal-cpp")]
        modes.push(("internal", Some(&internal)));
        for (mode, config) in modes {
            if mode == "external" && config.is_none() { continue; }
            let result = check_with_policy(p, config, &policy);
            assert_eq!(result.is_ok(), *accepted, "{name} {mode}: {result:?}");
            if !*accepted {
                assert!(result.unwrap_err().contains("warnings treated as errors"),
                    "{name} {mode}");
            }
        }
        if cc_available {
            let output = std::env::temp_dir().join(format!(
                "mini-c-source-pragma-parity-{name}-{}.s", std::process::id()));
            let gcc = std::process::Command::new("cc")
                .args(["-std=c11", "-S"])
                .args(*flags)
                .arg(&path).arg("-o").arg(&output)
                .output().unwrap();
            assert_eq!(gcc.status.success(), *accepted, "{name} GCC oracle: {}",
                String::from_utf8_lossy(&gcc.stderr));
            let _ = std::fs::remove_file(output);
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn pragma_pack_push_pop_and_nested_restore_alignment() {
    let path = std::env::temp_dir().join(format!("mini-c-pragma-pack-{}.c", std::process::id()));
    let source = r#"
typedef unsigned short uint16_t;
typedef unsigned int uint32_t;
typedef unsigned long uint64_t;

#pragma pack(push, 1)
struct u_long { unsigned long x; };
struct u_16 { uint16_t x; };
struct epoll_like { uint32_t a; uint64_t b; };
union u_union { char c; unsigned long l; };
#pragma pack(pop)

typedef char t_long_s[(sizeof(struct u_long) == sizeof(unsigned long)) ? 1 : -1];
typedef char t_long_a[(__alignof__(struct u_long) == 1) ? 1 : -1];
typedef char t_16_s[(sizeof(struct u_16) == 2) ? 1 : -1];
typedef char t_16_a[(__alignof__(struct u_16) == 1) ? 1 : -1];
typedef char t_epoll_s[(sizeof(struct epoll_like) == 12) ? 1 : -1];
typedef char t_epoll_a[(__alignof__(struct epoll_like) == 1) ? 1 : -1];
typedef char t_union_a[(__alignof__(union u_union) == 1) ? 1 : -1];

struct default_after_pop { unsigned long x; };
typedef char t_default_a[(__alignof__(struct default_after_pop) == __alignof__(unsigned long)) ? 1 : -1];

#pragma pack(push, 2)
struct outer_2 { char c; unsigned int i; };
#pragma pack(push, 1)
struct inner_1 { char c; unsigned int i; };
#pragma pack(push)
struct inner_same_1 { char c; unsigned int i; };
#pragma pack(pop)
#pragma pack(pop)
struct outer_2_restored { char c; unsigned int i; };
#pragma pack(pop)
struct back_to_default { char c; unsigned int i; };

typedef char t_outer_2_s[(sizeof(struct outer_2) == 6) ? 1 : -1];
typedef char t_outer_2_a[(__alignof__(struct outer_2) == 2) ? 1 : -1];
typedef char t_inner_1_s[(sizeof(struct inner_1) == 5) ? 1 : -1];
typedef char t_inner_1_a[(__alignof__(struct inner_1) == 1) ? 1 : -1];
typedef char t_inner_same_1_s[(sizeof(struct inner_same_1) == 5) ? 1 : -1];
typedef char t_outer_2_restored_a[(__alignof__(struct outer_2_restored) == 2) ? 1 : -1];
typedef char t_back_to_default_a[(__alignof__(struct back_to_default) == __alignof__(unsigned int)) ? 1 : -1];

#pragma pack(1)
struct bare_pack { char c; unsigned int i; };
#pragma pack()
struct bare_reset { char c; unsigned int i; };

typedef char t_bare_pack_s[(sizeof(struct bare_pack) == 5) ? 1 : -1];
typedef char t_bare_reset_a[(__alignof__(struct bare_reset) == __alignof__(unsigned int)) ? 1 : -1];
"#;
    std::fs::write(&path, source).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn pragma_pack_zero_restores_natural_layout_and_stack() {
    let path = std::env::temp_dir().join(format!("mini-c-pragma-pack-zero-{}.c", std::process::id()));
    let source = r#"
#pragma pack(1)
struct A { char c; int i; };
#pragma pack(0)
struct B { char c; int i; };
_Static_assert(sizeof(struct A) == 5 && sizeof(struct B) == 8, "reset sizes");
_Static_assert(_Alignof(struct A) == 1 && _Alignof(struct B) == _Alignof(int), "reset alignment");
typedef char t_pack_zero_size[(sizeof(struct A) == 5 && sizeof(struct B) == 8) ? 1 : -1];
typedef char t_pack_zero_align[(_Alignof(struct A) == 1 && _Alignof(struct B) == _Alignof(int)) ? 1 : -1];

#pragma pack(push, 2)
struct Outer2 { char c; int i; };
#pragma pack(push, 1)
struct Inner1 { char c; int i; };
#pragma pack(0)
struct NaturalInsideStack { char c; int i; };
#pragma pack(pop)
struct RestoredTop2 { char c; int i; };
#pragma pack(pop)
struct BackToNatural { char c; int i; };
_Static_assert(sizeof(struct Outer2) == 6 && sizeof(struct Inner1) == 5, "nested sizes");
_Static_assert(sizeof(struct NaturalInsideStack) == 8 && _Alignof(struct NaturalInsideStack) == _Alignof(int), "natural reset sizes");
_Static_assert(sizeof(struct RestoredTop2) == 6 && _Alignof(struct RestoredTop2) == 2, "saved stack restored");
_Static_assert(sizeof(struct BackToNatural) == 8 && _Alignof(struct BackToNatural) == _Alignof(int), "outer stack restored");

#pragma pack(1)
#pragma pack(push, 0)
struct PushedNatural { char c; int i; };
#pragma pack(pop)
struct PoppedPacked { char c; int i; };
#pragma pack(0)
struct FinalNatural { char c; int i; };
_Static_assert(sizeof(struct PushedNatural) == 8 && _Alignof(struct PushedNatural) == _Alignof(int), "push zero");
_Static_assert(sizeof(struct PoppedPacked) == 5 && _Alignof(struct PoppedPacked) == 1, "pop after push zero");
_Static_assert(sizeof(struct FinalNatural) == 8 && _Alignof(struct FinalNatural) == _Alignof(int), "final reset");
"#;
    std::fs::write(&path, source).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn pragma_pack_inside_records_uses_completion_state_across_directives() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-pragma-pack-inside-{}.c", std::process::id()));
    let source = r#"
struct StartPacked { char x;
#pragma pack(push, 1)
  int a; int b;
};
#pragma pack(pop)
_Static_assert(sizeof(struct StartPacked) == 9 && _Alignof(struct StartPacked) == 1,
    "completion applies push to whole record");

#pragma pack(push, 1)
struct EndNatural { char x;
#pragma pack(pop)
  int a; int b;
};
_Static_assert(sizeof(struct EndNatural) == 12 && _Alignof(struct EndNatural) == 4,
    "completion applies pop to whole record");

struct CompletionOnly { char x;
#pragma pack(push, 1)
  int a;
#pragma pack(pop)
  char y;
};
_Static_assert(sizeof(struct CompletionOnly) == 12 && _Alignof(struct CompletionOnly) == 4,
    "intermediate push must not survive completion");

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
    "completion uses final cap for all fields");

union PackedUnion { int a;
#pragma pack(push, 1)
  char x;
};
#pragma pack(pop)
_Static_assert(sizeof(union PackedUnion) == 4 && _Alignof(union PackedUnion) == 1,
    "union completion applies push");

#pragma pack(push, 1)
union NaturalUnion { char x;
#pragma pack(pop)
  int a;
};
_Static_assert(sizeof(union NaturalUnion) == 4 && _Alignof(union NaturalUnion) == 4,
    "union completion applies pop");

#pragma pack(push, 1)
struct Outer {
  struct Inner { char c; int i; } inner;
#pragma pack(pop)
  int y;
};
_Static_assert(sizeof(struct Inner) == 5 && _Alignof(struct Inner) == 1,
    "nested aggregate completes under its own policy");
_Static_assert(sizeof(struct Outer) == 12 && _Alignof(struct Outer) == 4,
    "outer aggregate completes after pop");

#pragma pack(push, 1)
struct BetweenPacked { char c; int i; };
#pragma pack(pop)
struct AfterPop { char c; int i; };
_Static_assert(sizeof(struct BetweenPacked) == 5 && _Alignof(struct BetweenPacked) == 1,
    "between-record pack");
_Static_assert(sizeof(struct AfterPop) == 8 && _Alignof(struct AfterPop) == 4,
    "between-record pop");
"#;
    std::fs::write(&path, source).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    assert!(check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled).is_ok(),
        "strict mode block directives: {:?}",
        check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled));
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn unnamed_union_bitfield_extent_passes_static_asserts_unpacked_and_packed() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-unnamed-union-bitfield-{}.c", std::process::id()));
    let source = r#"
union U0  { unsigned :0;  char c; };
union U9  { unsigned :9;  char c; };
union U17 { unsigned :17; char c; };
union U32 { unsigned :32; char c; };
_Static_assert(sizeof(union U0)==1 && sizeof(union U9)==2 &&
    sizeof(union U17)==3 && sizeof(union U32)==4, "unpacked extent");
_Static_assert(_Alignof(union U0)==1 && _Alignof(union U9)==1 &&
    _Alignof(union U17)==1 && _Alignof(union U32)==1, "unpacked alignment");
typedef char unpacked_stride[(sizeof(union U17[4])==12)?1:-1];

#pragma pack(push, 1)
union P0  { unsigned :0;  char c; };
union P9  { unsigned :9;  char c; };
union P17 { unsigned :17; char c; };
union P32 { unsigned :32; char c; };
#pragma pack(pop)
_Static_assert(sizeof(union P0)==1 && sizeof(union P9)==2 &&
    sizeof(union P17)==3 && sizeof(union P32)==4, "packed extent");
_Static_assert(_Alignof(union P0)==1 && _Alignof(union P9)==1 &&
    _Alignof(union P17)==1 && _Alignof(union P32)==1, "packed alignment");
typedef char packed_stride[(sizeof(union P17[4])==12)?1:-1];

#pragma pack(push, 2)
union P2_17 { unsigned :17; char c; };
union P2_named { unsigned :17; int member; };
#pragma pack(pop)
_Static_assert(sizeof(union P2_17)==3 && _Alignof(union P2_17)==1, "packed2 unnamed");
_Static_assert(sizeof(union P2_named)==4 && _Alignof(union P2_named)==2, "packed2 named");
"#;
    std::fs::write(&path, source).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn sizeof_grouped_and_compound_literal_postfix_checks_across_modes() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-sizeof-postfix-{}.c", std::process::id()));
    let source = r#"
struct S { long a; char c; };
int a[4];
_Static_assert(sizeof (a)[0] == 4, "grouped subscript");
_Static_assert(sizeof (struct S){0}.c == 1, "compound member");
_Static_assert(sizeof (struct S){0}.a == 8, "compound long member");
_Static_assert(sizeof (int[3]){0}[1] == 4, "compound element");
int f(void) { int side=0; int size=sizeof (a)[side++]; return side != 0 || size != 4; }
"#;
    std::fs::write(&path, source).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }
    std::fs::write(&path, "int a[4]; int f(void){return sizeof (a)[0;}\n").unwrap();
    let failure = check(p, None).unwrap_err();
    assert!(failure.contains("expected ']'"), "{failure}");
    std::fs::write(&path,
        "struct S { long a; }; int f(void){return sizeof (struct S){0}.missing;}\n"
    ).unwrap();
    let failure = check(p, None).unwrap_err();
    assert!(failure.contains("unknown struct member 'missing'"), "{failure}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_rejects_wasm32_oversized_sizeof_and_preserves_lp64() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-wasm32-sizeof-{}.c", std::process::id()));
    std::fs::write(&path,
        "unsigned long f(void) { return sizeof(int [1073741824]); }\n").unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "LP64 type-name: {:?}", check(p, None));
    std::fs::write(&path,
        "int huge[1073741824]; unsigned long f(void) { return sizeof huge; }\n").unwrap();
    assert!(check(p, None).is_ok(), "LP64 declared array: {:?}", check(p, None));
    for (source, expected) in [
        ("unsigned long f(void) { return sizeof(int [1073741824]); }\n",
         "object size exceeds target size limit"),
        ("int huge[1073741824];\n",
         "object size exceeds target size limit"),
        ("int huge[4294967296];\n",
         "array bound exceeds target size limit"),
    ] {
        std::fs::write(&path, source).unwrap();
        let error = check_with_target_mode(
            p, None, &WarningPolicy::default(), GnuExtensions::Enabled, Target::wasm32()
        ).unwrap_err();
        assert!(error.contains(expected), "{source}: {error}");
    }
    std::fs::write(&path, concat!(
        "unsigned long f(void) { return sizeof(int[4]); }\n",
        "_Static_assert(sizeof(int[4]) == 16UL, \"small type-name\");\n",
        "_Static_assert(sizeof(void *) == 4UL, \"pointer width\");\n"
    )).unwrap();
    assert!(check_with_target_mode(
        p, None, &WarningPolicy::default(), GnuExtensions::Enabled, Target::wasm32()
    ).is_ok());
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn empty_gnu_attribute_slots_check_raw_and_macro_expanded_sources() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-empty-attributes-{}.c", std::process::id()));
    let raw = r#"
int noop(void) __attribute__(());
int hinted(void) __attribute__((, pure,));
int checked(int x) __attribute__((, __nonnull__(1),));
extern void fatal(void) __attribute__((, __noreturn__, ,));
"#;
    std::fs::write(&path, raw).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }

    let macro_source = r#"
#define EMPTY
int noop(void) __attribute__((EMPTY));
int hinted(void) __attribute__((EMPTY pure EMPTY));
int checked(int x) __attribute__((, EMPTY, __nonnull__(1), EMPTY,));
"#;
    std::fs::write(&path, macro_source).unwrap();
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "macro internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "macro internal-stream: {:?}", check(p, Some(&stream)));
    }
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "macro cc: {:?}", check(p, Some(&cc)));
    }
    assert!(check(p, None).unwrap_err().contains("unsupported GNU attribute 'EMPTY'"));

    std::fs::write(&path, "int bad(void) __attribute__((, unknown_extension,));\n").unwrap();
    let failure = check(p, None).unwrap_err();
    assert!(failure.contains("unsupported GNU attribute 'unknown_extension'"), "{failure}");
    std::fs::write(&path, "int bad(void) __attribute__((, pure;\n").unwrap();
    assert!(check(p, None).is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn leading_comments_preserve_pack_layout_and_diagnostic_directives() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-leading-comment-directives-{}.c", std::process::id()));
    let pack_source = r#"
/* leading comment */ #pragma pack(push, 1)
struct A { char c; int i; };
#pragma pack(pop)
_Static_assert(sizeof(struct A) == 5, "leading pack");
/* multi
   line */ #pragma pack(push, 2)
struct B { char c; int i; };
#pragma pack(pop)
_Static_assert(sizeof(struct B) == 6 && _Alignof(struct B) == 2, "multiline pack");
// line comment
#pragma pack(push, 1)
struct C { char c; long l; };
#pragma pack(pop)
_Static_assert(sizeof(struct C) == 9 && _Alignof(struct C) == 1, "line comment pack");
"#;
    std::fs::write(&path, pack_source).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    assert!(check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled).is_ok(),
        "strict mode must preserve raw directive layout");
    #[cfg(feature = "internal-cpp")]
    {
        let internal = preprocess::Config { executable: "internal".into(), args: Vec::new() };
        assert!(check(p, Some(&internal)).is_ok(), "internal: {:?}", check(p, Some(&internal)));
        let stream = preprocess::Config { executable: "internal-stream".into(), args: Vec::new() };
        assert!(check(p, Some(&stream)).is_ok(), "internal-stream: {:?}", check(p, Some(&stream)));
    }
    let cc = preprocess::Config::default();
    if std::process::Command::new(&cc.executable).arg("--version").output().is_ok() {
        assert!(check(p, Some(&cc)).is_ok(), "cc: {:?}", check(p, Some(&cc)));
    }

    for source in [
        "/* leading */ #pragma GCC diagnostic error \"-Wunused-variable\"\nint f(void) { int unused = 0; return 1; }\n",
        "/* multi\nline */ #pragma GCC diagnostic error \"-Wunused-variable\"\nint f(void) { int unused = 0; return 1; }\n",
    ] {
        std::fs::write(&path, source).unwrap();
        let failure = check_with_policy(p, None, &WarningPolicy::default()).unwrap_err();
        assert!(failure.contains("warnings treated as errors"), "{failure}");
    }

    std::fs::write(&path,
        "int before; /* c */ #pragma pack(1)\nstruct S { char c; int i; };\n"
    ).unwrap();
    assert!(check(p, None).is_err());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn keyword_identifiers_reject_while_labels_and_normal_names_check() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-keyword-identifiers-{}.c", std::process::id()));
    let valid = r#"
typedef int T;
int value;
struct Entry { int member; };
int f(int x) {
    if (x) goto done;
    return value + sizeof(struct Entry);
done:
    return 0;
}
int g(void) { goto T; { T: return 1; } }
"#;
    std::fs::write(&path, valid).unwrap();
    let p = path.to_str().unwrap();
    assert!(check(p, None).is_ok(), "none: {:?}", check(p, None));
    assert!(check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled).is_ok(),
        "strict labels, goto and typedef namespace");

    for source in [
        "int goto;\n",
        "int f(void) { return goto; }\n",
        "struct S { int goto; };\n",
        "int sizeof;\n",
        "struct S { int sizeof; };\n",
        "struct S { int x; }; int f(void) { struct S s = {0}; return s.goto; }\n",
    ] {
        std::fs::write(&path, source).unwrap();
        assert!(check(p, None).is_err(), "accepted keyword identifier: {source}");
    }

    let contextual = "int asm;\nint typeof;\nint f(void) { return asm + typeof; }\n";
    std::fs::write(&path, contextual).unwrap();
    assert!(check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled).is_ok(),
        "strict C11 treats asm and typeof as identifiers");
    assert!(check(p, None).is_err(), "GNU mode reserves asm and typeof");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn block_scope_extern_objects_check_composites_shadowing_and_conflicts() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-block-scope-extern-{}.c", std::process::id()));
    let p = path.to_str().unwrap();
    let valid = r#"
int file_array[3];
int read(void) {
    extern int file_array[];
    extern int file_array[3];
    extern int pending[];
    extern int pending[2];
    extern int pending[];
    return (int)sizeof file_array + (int)sizeof pending + pending[0];
}
static int hidden = 7;
int shadowed(void) {
    int hidden = 1;
    { extern int hidden; return hidden; }
}
int external_only(void) { extern int external; return external; }
"#;
    std::fs::write(&path, valid).unwrap();
    assert!(check(p, None).is_ok(), "valid block externs: {:?}", check(p, None));
    assert!(check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled).is_ok(),
        "strict C11 block externs: {:?}",
        check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled));

    for (source, message) in [
        ("int f(void) { extern int x; extern long x; return x; }\n", "conflicting declaration"),
        ("int f(void) { int x; extern int x; return x; }\n", "duplicate declaration"),
        ("int f(void) { extern int x; int x; return x; }\n", "duplicate declaration"),
        ("int f(void) { extern int x = 1; return x; }\n", "cannot have an initializer"),
        ("int f(void) { extern int x; } static int x;\n", "conflicting linkage"),
    ] {
        std::fs::write(&path, source).unwrap();
        let failure = check(p, None).unwrap_err();
        assert!(failure.contains(message), "expected '{message}', got: {failure}");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn constant_shift_static_asserts_match_gcc_oracle() {
    use std::process::Command;
    let path = std::env::temp_dir().join(format!(
        "mini-c-shift-const-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let object = path.with_extension("o");
    let p = path.to_str().unwrap();
    let cases = [
        ("_Static_assert((1 << 30) == 1073741824, \"valid\");\n", true, None),
        ("_Static_assert((0 << 31) == 0, \"zero high shift\");\n", true, None),
        ("_Static_assert((0x40000000u << 2) == 0, \"unsigned wrap\");\n", true, None),
        ("_Static_assert((0x40000000u << 1) == 0x80000000u, \"unsigned\");\n", true, None),
        ("_Static_assert((1073741824 << 2) == 0, \"overflow\");\n", false,
         Some("signed integer overflow")),
        ("_Static_assert((1 << 31) == 0, \"sign\");\n", false,
         Some("signed integer overflow")),
        ("_Static_assert((-1 << 1) == -2, \"negative\");\n", false,
         Some("left shift of negative")),
        ("_Static_assert((1 << 32) == 0, \"count\");\n", false,
         Some("shift count out of range")),
        ("_Static_assert((1 >> -1) == 0, \"negative count\");\n", false,
         Some("shift count out of range")),
        ("_Static_assert((1u << 32) == 0, \"unsigned count\");\n", false,
         Some("shift count out of range")),
    ];
    let gcc_available = Command::new("cc").arg("--version").output().is_ok();
    for (source, valid, message) in cases {
        std::fs::write(&path, source).unwrap();
        let actual = check(p, None);
        assert_eq!(actual.is_ok(), valid, "{source}: {actual:?}");
        if let Some(message) = message {
            let failure = actual.unwrap_err();
            assert!(failure.contains(message), "expected '{message}', got: {failure}");
        }
        if gcc_available {
            let compiled = Command::new("cc")
                .args(["-std=c11", "-pedantic-errors", "-c", p, "-o"])
                .arg(&object).output().unwrap();
            assert_eq!(compiled.status.success(), valid,
                "GCC diverged for {source}: {}",
                String::from_utf8_lossy(&compiled.stderr));
        }
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&object);
}

#[test]
fn asm_group_matching_constraints_match_gcc_oracle() {
    use std::process::Command;
    let path = std::env::temp_dir().join(format!(
        "mini-c-asm-matching-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let object = path.with_extension("o");
    let p = path.to_str().unwrap();
    let cases = [
        (r#"int f(int v) { int a,b,c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+0"(v)); return a+b+c; }"#, false),
        (r#"int f(int v) { int a,b,c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+1"(v)); return a+b+c; }"#, false),
        (r#"int f(int v) { int a,b,c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "+00"(v)); return a+b+c; }"#, false),
        (r#"int f(int v) { int a,b,c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "0"(v)); return a+b+c; }"#, true),
        (r#"int f(int v) { int a,b,c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "2"(v)); return a+b+c; }"#, true),
        (r#"int f(int v) { int a,b,c; __asm__("" : "=r"(a), "=r"(b), "=r"(c) : "02"(v)); return a+b+c; }"#, true),
        (r#"int f(int x){ __asm__ volatile("addl $7,%0" : "+r"(x) : : "cc"); return x; }"#, true),
        (r#"int f(int *p,int v){ __asm__ volatile("addl %1,%0" : "+m"(*p) : "r"(v) : "cc"); return *p; }"#, true),
    ];
    let gcc_available = Command::new("cc").arg("--version").output().is_ok();
    for (source, valid) in cases {
        std::fs::write(&path, source).unwrap();
        let actual = check(p, None);
        assert_eq!(actual.is_ok(), valid, "{source}: {actual:?}");
        if gcc_available {
            let compiled = Command::new("cc")
                .args(["-std=gnu11", "-S", p, "-o"])
                .arg(&object).output().unwrap();
            assert_eq!(compiled.status.success(), valid,
                "GCC diverged for {source}: {}",
                String::from_utf8_lossy(&compiled.stderr));
        }
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&object);
}

#[test]
fn comma_inline_aggregate_identity_matches_gcc_oracle() {
    use std::process::Command;
    let path = std::env::temp_dir().join(format!(
        "mini-c-comma-struct-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let cases = [
        (r#"struct S { int n; } a, b;
struct { int n; } x, y;
void copy(void) { a = b; x = y; }"#, true),
        (r#"struct S { int n; } *p, a[2], b;
void f(void) { p = &b; p = a; a[0] = b; }"#, true),
        (r#"struct S { int n; } a, b, *p = &a;
void f(void) { struct S *q = &b; a = b; p = q; }"#, true),
        (r#"struct { int n; } *p, a[2], b;
void f(void) { p = &b; p = a; a[0] = b; }"#, true),
        (r#"struct { int n; } a, *p = &a;
void f(void) { p->n = 1; a = *p; }"#, true),
        (r#"union U { int n; long l; } ua, ub;
enum E { E0, E1 } e1, e2;
enum { A0, A1 } a1, a2;
typedef struct { int n; } T, *TP;
void f(void) {
    ua = ub; e1 = e2; a1 = a2;
    T t = {1}; TP p = &t; p->n = t.n;
}"#, true),
        (r#"int f(void) {
    struct L { int n; } a = {1}, *p = &a, arr[2];
    struct { int n; } x = {2}, y = {3};
    arr[0] = a; *p = arr[0]; x = y;
    return a.n + x.n;
}"#, true),
        (r#"int f(void) {
    struct L { int n; } a = {1}, b = a, *p = &b;
    struct { int n; } x = {2}, y = x;
    return a.n + b.n + p->n + x.n + y.n;
}"#, true),
        (r#"enum E { A } x, y; enum E z = A;
void f(void) { x = y; z = A; }"#, true),
        (r#"struct Named { int n; } na, nb;
int f(void) {
    struct Named { long n; } local = {1}, *p = &local;
    local = *p;
    return (int)local.n;
}"#, true),
        (r#"struct Outer { struct Inner { int n; } a, b; struct { int n; } *p, q[2]; };
struct Outer o;
void f(void) { o.a = o.b; o.p = &o.q[0]; o.q[0] = o.q[1]; o.p->n = o.a.n; }"#, true),
        (r#"int f(a, b) struct S { int n; } a, b; { a = b; return a.n; }"#, true),
        (r#"int f(a, b) struct S { int n; } b, a; { a = b; return a.n; }"#, true),
        (r#"struct { int n; } a, b; struct { int n; } c, d;
void f(void) { a = b; c = d; }"#, true),
        (r#"struct S { int n; } a; struct S { int n; } b;"#, false),
        (r#"int f(void) { struct S { int n; } a, b; struct S { int n; } c, d; return 0; }"#, false),
        (r#"struct { int n; } a, b; struct { int n; } c, d;
void f(void) { a = c; }"#, false),
        (r#"struct { int n; } *p, b; struct { int n; } *q, c;
void f(void) { p = q; }"#, false),
        (r#"enum E { A } x, y; enum E { B } z;"#, false),
    ];
    let gcc_available = Command::new("cc").arg("--version").output().is_ok();
    for (source, valid) in cases {
        std::fs::write(&path, source).unwrap();
        let actual = check(p, None);
        assert_eq!(actual.is_ok(), valid, "{source}: {actual:?}");
        if gcc_available {
            let compiled = Command::new("cc")
                .args(["-std=c11", "-pedantic-errors", "-fsyntax-only", p])
                .output().unwrap();
            assert_eq!(compiled.status.success(), valid,
                "GCC diverged for {source}: {}",
                String::from_utf8_lossy(&compiled.stderr));
        }
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn vla_alignof_queries_match_gcc_oracle() {
    use std::process::Command;
    let path = std::env::temp_dir().join(format!(
        "mini-c-vla-align-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let cases = [
        (r#"int f(int n) {
    typedef int Row[n];
    _Static_assert(_Alignof(Row) == _Alignof(int), "alignment");
    int a = _Alignof(int[n++]);
    return a == 4 && n == 7;
}"#, true),
        (r#"int f(int n) {
    typedef long LRow[n];
    typedef char CRow[n];
    typedef int (*P)[n];
    typedef int A[n];
    typedef A B;
    _Static_assert(_Alignof(LRow) == _Alignof(long), "long");
    _Static_assert(_Alignof(CRow) == 1, "char");
    _Static_assert(_Alignof(P) == _Alignof(void *), "pointer");
    _Static_assert(_Alignof(B) == _Alignof(int), "alias");
    _Static_assert(_Alignof(int[n]) == _Alignof(int), "raw");
    return _Alignof(int[n][3]) == 4
        && _Alignof(int[3][n]) == 4
        && _Alignof(int (*)[n]) == (int)sizeof(void *)
        && _Alignof(A[2]) == 4;
}"#, true),
        (r#"int side;
int bump(void) { side++; return 3; }
int f(int n) {
    return _Alignof(int[bump()]) == 4
        && _Alignof(int (*)[bump()]) == (int)sizeof(void *)
        && side == 0;
}"#, true),
        (r#"int n;
int a = _Alignof(int[n++]);"#, true),
        (r#"int f(int n) {
    return _Alignof(int (*)(int (*)[n])) == (int)sizeof(void *)
        && _Alignof(int[1/0]) == 4;
}"#, true),
        (r#"typedef int Incomplete[];
int f(void) { return _Alignof(Incomplete); }"#, false),
        (r#"int f(void) { return _Alignof(int[]); }"#, false),
        (r#"int f(void) { return _Alignof(void); }"#, false),
        (r#"struct F;
int f(void) { return _Alignof(struct F); }"#, false),
        (r#"int f(int n) { return _Alignof(int[n][]); }"#, false),
        (r#"int f(int n) { return _Alignof(int[][n]); }"#, false),
        (r#"int f(int n) { return _Alignof(int[-1]); }"#, false),
        (r#"int f(int n) { return _Alignof(int[0]); }"#, false),
        (r#"int f(int *p) { return _Alignof(int[p]); }"#, false),
        (r#"int f(int n) { return _Alignof(int[x]); }"#, false),
        (r#"int f(int n) {
    typedef int Row[n];
    _Static_assert(sizeof(Row) == 4, "sizeof");
    return 0;
}"#, false),
    ];
    let gcc_available = Command::new("cc").arg("--version").output().is_ok();
    for (source, valid) in cases {
        std::fs::write(&path, source).unwrap();
        let actual = check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled);
        assert_eq!(actual.is_ok(), valid, "{source}: {actual:?}");
        if gcc_available {
            let compiled = Command::new("cc")
                .args(["-std=c11", "-pedantic-errors", "-fsyntax-only", p])
                .output().unwrap();
            assert_eq!(compiled.status.success(), valid,
                "GCC diverged for {source}: {}",
                String::from_utf8_lossy(&compiled.stderr));
        }
    }
    if gcc_available {
        let source = "int f(int n) { return _Alignof(int[0]); }";
        std::fs::write(&path, source).unwrap();
        assert!(check(p, None).is_ok());
        let compiled = Command::new("cc")
            .args(["-std=gnu11", "-fsyntax-only", p]).output().unwrap();
        assert!(compiled.status.success(), "{}", String::from_utf8_lossy(&compiled.stderr));
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn cli_check_scales_over_ordinary_calls_while_preserving_builtin_diagnostics() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-builtin-dispatch-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let mut source = String::from(
        "static int ordinary(int x) { return x + 1; }\n\
         int f(int x) {\n",
    );
    for _ in 0..10_000 {
        source.push_str("x = ordinary(x);\n");
    }
    source.push_str(
        "return __builtin_ctz((unsigned)x) + __builtin_popcount((unsigned)x);\n}\n",
    );
    std::fs::write(&path, source).unwrap();
    assert!(check(p, None).is_ok(), "ordinary calls: {:?}", check(p, None));

    for source in [
        "int f(int a, int b, int *out) { return __builtin_add_overflow(a, b, out); }\n",
        "void f(void) { __builtin_abort(); }\n",
        "int f(double x) { return __builtin_isnan(x); }\n",
    ] {
        std::fs::write(&path, source).unwrap();
        assert!(check(p, None).is_ok(), "{source}: {:?}", check(p, None));
    }
    for source in [
        "void f(int *p) { __sync_fetch_and_add(p, 1); }\n",
        "void f(void) { __builtin_fake(); }\n",
    ] {
        std::fs::write(&path, source).unwrap();
        let failure = check(p, None).unwrap_err();
        assert!(failure.contains("unsupported compiler builtin"), "{failure}");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_static_initializer_constants_and_runtime_boundaries() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-static-initializer-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let cases = [
        ("extern double runtime(void); double bad = runtime();\n", false),
        ("struct S { int x; }; extern struct S get(void); struct S also_bad = get();\n", false),
        ("struct S { double x; }; extern double runtime(void); static struct S bad = { runtime() };\n", false),
        ("static int ok = 1.75; int main(void) { return ok; }\n", true),
        ("static int ok = 1.75 + 0.25; int main(void) { return ok; }\n", true),
        ("struct S { int x; }; static struct S s = { 1.75 }; int main(void) { return s.x; }\n", true),
        ("extern double runtime(void); struct S {int x;}; extern struct S get(void); int f(void) { double a = runtime(); struct S b = get(); return (int)a + b.x; }\n", true),
    ];
    for (source, accepted) in cases {
        std::fs::write(&path, source).unwrap();
        match check(p, None) {
            Ok(()) => assert!(accepted, "unexpected acceptance: {source}"),
            Err(error) => {
                assert!(!accepted, "unexpected rejection: {source}: {error}");
                assert!(error.contains("constant expression"), "{source}: {error}");
            }
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn static_assert_checks_block_and_file_scope_conditions() {
    let path = std::env::temp_dir().join(format!("mini-c-static-assert-{}.c", std::process::id()));
    let p = path.to_str().unwrap();
    std::fs::write(&path, r#"
_Static_assert(sizeof(int) == 4, "file");
int f(void) { _Static_assert(sizeof(struct { char c; int i; }) == 8, "block"); return 0; }
"#).unwrap();
    assert!(check(p, None).is_ok(), "valid static assertions: {:?}", check(p, None));
    std::fs::write(&path, "_Static_assert(sizeof(int) == 8, \"bad layout\");\n").unwrap();
    let failure = check(p, None).unwrap_err();
    assert!(failure.contains("static assertion failed: \"bad layout\""), "{failure}");
    std::fs::write(&path, "int f(int x) { _Static_assert(x, \"not constant\"); return 0; }\n").unwrap();
    let failure = check(p, None).unwrap_err();
    assert!(failure.contains("_Static_assert requires an integer constant expression"), "{failure}");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_va_list_helpers_accept_valid_va_arg_but_reject_invalid_contexts() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-va-list-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let accepted = [
        "typedef __builtin_va_list va_list;\nstatic int first(va_list ap) { return __builtin_va_arg(ap, int); }\nint f(int n, ...) { va_list ap; __builtin_va_start(ap, n); int r = first(ap); __builtin_va_end(ap); return r; }\n",
        "typedef __builtin_va_list va_list;\nstatic void copy(va_list dest, va_list src) { va_list tmp; __builtin_va_copy(tmp, src); __builtin_va_end(tmp); }\n",
        "typedef __builtin_va_list va_list;\nstatic int via_ptr(__builtin_va_list *ap) { return __builtin_va_arg(*ap, int); }\n",
    ];
    for source in accepted {
        std::fs::write(&path, source).unwrap();
        assert!(check(p, None).is_ok(), "unexpected rejection: {source}: {:?}", check(p, None));
    }
    let rejected = [
        ("typedef __builtin_va_list va_list;\nint f(int x) { va_list ap; __builtin_va_start(ap, x); return 0; }\n", "requires a variadic function definition"),
        ("typedef __builtin_va_list va_list;\nstatic int first(int x) { return __builtin_va_arg(x, int); }\n", "requires a __builtin_va_list"),
        ("typedef __builtin_va_list va_list;\nvoid f(va_list ap) { va_list copy; __builtin_va_copy(copy, 1); }\n", "requires a __builtin_va_list"),
    ];
    for (source, message) in rejected {
        std::fs::write(&path, source).unwrap();
        let failure = check(p, None).unwrap_err();
        assert!(failure.contains(message), "unexpected failure: {source}: {failure}");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_target_validation_rejects_unrepresentable_models_and_preserves_layouts() {
    let path = std::env::temp_dir().join(format!("mini-c-target-validate-{}.c", std::process::id()));
    let p = path.to_str().unwrap();
    std::fs::write(&path, "int f(void) { return sizeof(int); }\n").unwrap();
    for (target, width_field) in [
        (Target { int_bits: 17, ..Target::default() }, "int_bits"),
        (Target { int_bits: 24, ..Target::default() }, "int_bits"),
        (Target { long_bits: 24, ..Target::default() }, "long_bits"),
        (Target { pointer_bits: 16, ..Target::wasm32() }, "pointer_bits"),
        (Target { pointer_bits: 32, ..Target::default() }, "pointer_bits"),
    ] {
        let first = check_with_target_mode(
            p, None, &WarningPolicy::default(), GnuExtensions::Enabled, target
        ).expect_err("invalid target must fail CLI validation");
        let second = check_with_target_mode(
            p, None, &WarningPolicy::default(), GnuExtensions::Enabled, target
        ).expect_err("invalid target diagnostics must be deterministic");
        assert_eq!(first, second, "{target:?}");
        assert!(first.contains("invalid target:"), "{target:?}: {first}");
        assert!(first.contains(width_field), "{target:?}: {first}");
    }

    for target in [
        Target::default(),
        Target::wasm32(),
        Target { char_is_signed: false, int_bits: 16, long_bits: 32, pointer_bits: 32 },
        Target { char_is_signed: true, int_bits: 16, long_bits: 32, pointer_bits: 64 },
        Target { char_is_signed: true, int_bits: 32, long_bits: 32, pointer_bits: 64 },
        Target { char_is_signed: true, int_bits: 64, long_bits: 64, pointer_bits: 64 },
    ] {
        let source = format!(concat!(
            "_Static_assert(sizeof(int) == {}, \"int\");",
            "_Static_assert(sizeof(long) == {}, \"long\");",
            "_Static_assert(sizeof(void *) == {}, \"pointer\");",
            "_Static_assert(sizeof(long double) == 16, \"long double\");",
            "struct Layout {{ char c; short s; int i; long l; long long ll;",
            " void *p; double d; long double ld; }};",
            "int probe(void) {{ return sizeof(struct Layout); }}"
        ), target.int_bits / 8, target.long_bits / 8, target.pointer_bits / 8);
        std::fs::write(&path, source).unwrap();
        check_with_target_mode(
            p, None, &WarningPolicy::default(), GnuExtensions::Enabled, target
        ).unwrap_or_else(|error| panic!("{target:?}: {error}"));
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_checks_dense_and_repeated_initializers() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-dense-initializers-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let mut dense = String::new();
    for i in 0..4096 {
        if i > 0 { dense.push(','); }
        dense.push_str(&(i % 257).to_string());
    }
    let mut designators = String::new();
    for i in 0..1024 {
        if i > 0 { designators.push(','); }
        designators.push_str(&format!("[{}][{}]={}", (i / 4) % 4, i % 4, i));
    }
    let source = format!(concat!(
        "int dense[4096] = {{ {} }};\n",
        "int grid[4][4] = {{ {} }};\n",
        "union U {{ unsigned a:3; unsigned b:5; }};\n",
        "union U u = {{ .a=1, .b=3, .a=5 }};\n",
        "int repeated[8] = {{ [0]=1, [7]=2, [0]=3 }};\n",
    ), dense, designators);
    std::fs::write(&path, source).unwrap();
    check(p, None).unwrap_or_else(|error| panic!("dense initializer rejected: {error}"));
    std::fs::remove_file(path).unwrap();
}

#[cfg(feature = "internal-cpp")]
#[test]
fn internal_stream_spelling_reuse_preserves_cli_token_and_origin_parity() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let dir = std::env::temp_dir().join(format!(
        "mini-c-cli-stream-parity-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("parity.c");
    std::fs::write(&root, concat!(
        "#define CAT(a,b) a ## b\n",
        "#define STR(x) #x\n",
        "#define APPLY(f,x) f(x)\n",
        "#define PICK(x) ((x) + CAT(v, 12))\n",
        "int v12 = 5;\n",
        "int CAT(val, ue) = 7;\n",
        "int compute(void) { return APPLY(PICK, 3); }\n",
        "const char *text = STR(hello world);\n",
        "const char *spliced = \"ab\\\n",
        "cd\";\n",
        "/* ordinary comment */\n",
        "#line 40 \"logical.h\"\n",
        "int line_value = __LINE__;\n",
    )).unwrap();
    let args: Vec<OsString> = ["-E", "-std=c11", "-nostdinc"].into_iter()
        .map(OsString::from).collect();
    let batch = preprocess::Config { executable: "internal".into(), args: args.clone() };
    let streamed = preprocess::Config { executable: "internal-stream".into(), args: args.clone() };
    for (label, config) in [("internal", &batch), ("internal-stream", &streamed)] {
        let result = check(root.to_str().unwrap(), Some(config));
        assert!(result.is_ok(), "{label}: {result:?}");
    }
    if std::process::Command::new("cc").arg("--version").output().is_ok() {
        let external = preprocess::Config { executable: "cc".into(), args };
        let result = check(root.to_str().unwrap(), Some(&external));
        assert!(result.is_ok(), "host cc: {result:?}");
    }

    std::fs::write(&root, concat!(
        "#define ID(x) x\n",
        "#define CAT(a,b) a ## b\n",
        "#line 20 \"macro_virtual.h\"\n",
        "int CAT(bad, name) = ;\n",
    )).unwrap();
    let batch_error = check(root.to_str().unwrap(), Some(&batch)).unwrap_err();
    let stream_error = check(root.to_str().unwrap(), Some(&streamed)).unwrap_err();
    assert_eq!(stream_error, batch_error, "CLI macro/origin diagnostic parity");
    assert!(stream_error.contains("macro_virtual.h:20:"), "{stream_error}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn raw_buffered_check_shares_policy_discovery_for_false_positives_and_real_pragmas() {
    let path = std::env::temp_dir().join(format!(
        "mini-c-raw-policy-discovery-{}-{}.c", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos()));
    let p = path.to_str().unwrap();
    let mut false_positive = String::from("int package_diagnostics;\n");
    for index in 0..64 {
        false_positive.push_str(&format!("int ordinary_{index};\n"));
    }
    std::fs::write(&path, &false_positive).unwrap();
    reset_raw_policy_builds();
    assert!(check(p, None).is_ok(), "false-positive identifiers: {:?}", check(p, None));
    assert_eq!(raw_policy_builds(), 1, "raw check builds both policies once");
    reset_raw_policy_builds();
    assert!(check_with_mode(p, None, &WarningPolicy::default(), GnuExtensions::Disabled).is_ok(),
        "strict mode preserves raw policy discovery");
    assert_eq!(raw_policy_builds(), 1, "strict raw check builds both policies once");

    std::fs::write(&path, concat!(
        "#line 7 \"logical.h\"\n",
        "int package_diagnostics;\n",
        "int pack_diagnostic_value;\n",
    )).unwrap();
    reset_raw_policy_builds();
    assert!(check(p, None).is_ok(), "#line plus false positives: {:?}", check(p, None));
    assert_eq!(raw_policy_builds(), 1);

    std::fs::write(&path, concat!(
        "int package_diagnostics;\n",
        "#pragma pack(push, 1)\n",
        "struct Packed { char c; int i; };\n",
        "#pragma pack(pop)\n",
        "struct Natural { char c; int i; };\n",
        "_Static_assert(sizeof(struct Packed) == 5, \"packed\");\n",
        "_Static_assert(sizeof(struct Natural) == 8, \"natural\");\n",
        "#pragma GCC diagnostic error \"-Wunused-variable\"\n",
        "int warning_region(void) { int unused = 0; return 1; }\n",
        "#pragma GCC diagnostic ignored \"-Wunused-variable\"\n",
        "int ignored_region(void) { int unused_too = 0; return 1; }\n",
    )).unwrap();
    reset_raw_policy_builds();
    let failure = check_with_policy(p, None, &WarningPolicy::default())
        .expect_err("diagnostic error pragma must promote unused-variable");
    assert!(failure.contains("warnings treated as errors"), "{failure}");
    assert_eq!(raw_policy_builds(), 1);
    reset_raw_policy_builds();
    let _ = check_recovering_mode(p, None, 10, &WarningPolicy::default(), GnuExtensions::Enabled);
    assert_eq!(raw_policy_builds(), 1, "recovering raw check shares one discovery build");

    std::fs::write(&path,
        "#pragma GCC diagnostic ignored \"-Wunused-variable\"\n\
         int quiet(void) { int unused = 0; return 1; }\n").unwrap();
    let mut base = WarningPolicy::default();
    base.apply_flag("-Wunused-variable").unwrap();
    reset_raw_policy_builds();
    assert!(check_with_policy(p, None, &base).is_ok(),
        "ignored diagnostic pragma must suppress enabled warning: {:?}",
        check_with_policy(p, None, &base));
    assert_eq!(raw_policy_builds(), 1);
    std::fs::remove_file(path).unwrap();
}

#[cfg(feature = "internal-cpp")]
#[test]
fn bare_function_like_macro_names_match_cli_modes_and_gcc() {
    use std::time::{SystemTime, UNIX_EPOCH};
    const BODY_TOKENS: usize = 512;
    const BARE_USES: usize = 64;
    let wide_body = std::iter::repeat_n("1", BODY_TOKENS)
        .collect::<Vec<_>>().join(" ");
    let references = std::iter::repeat_n("(WIDE == 0)", BARE_USES)
        .collect::<Vec<_>>().join(" + ");
    let source = format!(concat!(
        "#define WIDE(x) {}\n",
        "#define SCALE(x) ((x) * 2)\n",
        "#define OBJ 17\n",
        "#define ZERO() 9\n",
        "int (*WIDE)(int);\n",
        "int (*ZERO)(void);\n",
        "int apply(int x) {{ return SCALE(x) + OBJ + ZERO(); }}\n",
        "int zero_ref(void) {{ return ZERO == 0; }}\n",
        "int bare_refs(void) {{ return {}; }}\n",
    ), wide_body, references);
    let dir = std::env::temp_dir().join(format!(
        "mini-c-cli-bare-macro-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("bare.c");
    std::fs::write(&root, &source).unwrap();
    let args: Vec<OsString> = ["-E", "-std=c11", "-nostdinc"].into_iter()
        .map(OsString::from).collect();
    let internal = preprocess::Config { executable: "internal".into(), args: args.clone() };
    let streamed = preprocess::Config { executable: "internal-stream".into(), args: args.clone() };
    for (label, config) in [("internal", &internal), ("internal-stream", &streamed)] {
        let result = check(root.to_str().unwrap(), Some(config));
        assert!(result.is_ok(), "{label}: {result:?}");
    }
    let scan = |text: &str| {
        mini_c_syntax::lexer::scan(text).expect("scan preprocessed output").into_iter()
            .map(|token| token.text.to_string()).collect::<Vec<_>>()
    };
    let internal_tokens = scan(
        &preprocess::file(&root, &internal).expect("internal CPP output"));
    let cc_available = std::process::Command::new("cc").arg("--version").output().is_ok();
    if cc_available {
        let external = preprocess::Config { executable: "cc".into(), args: args.clone() };
        let result = check(root.to_str().unwrap(), Some(&external));
        assert!(result.is_ok(), "host cc: {result:?}");
        let external_tokens = scan(
            &preprocess::file(&root, &external).expect("host cc output"));
        assert_eq!(external_tokens, internal_tokens, "internal/host cc token parity");
        let gcc = std::process::Command::new("cc")
            .args(["-std=c11", "-E", "-P", "-nostdinc"])
            .arg(&root).output().unwrap();
        assert!(gcc.status.success(), "GCC oracle: {}",
            String::from_utf8_lossy(&gcc.stderr));
        let gcc_tokens = scan(std::str::from_utf8(&gcc.stdout).unwrap());
        assert_eq!(gcc_tokens, internal_tokens, "GCC -E -P token parity");
    }

    let invalid = source.replace(
        "int zero_ref(void) { return ZERO == 0; }",
        "int zero_ref(void) { return ZERO + missing; }",
    );
    std::fs::write(&root, invalid).unwrap();
    let batch_error = check(root.to_str().unwrap(), Some(&internal)).unwrap_err();
    let stream_error = check(root.to_str().unwrap(), Some(&streamed)).unwrap_err();
    assert_eq!(stream_error, batch_error, "bare macro diagnostic parity");
    assert!(batch_error.contains(":8:"), "{batch_error}");
    assert!(batch_error.contains("missing"), "{batch_error}");
}

#[cfg(feature = "internal-cpp")]
#[test]
fn internal_line_splices_match_gcc_in_cli_and_map_leading_continuation_locations() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let dir = std::env::temp_dir().join(format!(
        "mini-c-cli-splice-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("splice.c");
    let p = root.to_str().unwrap();
    let args: Vec<OsString> = ["-E", "-std=c99", "-nostdinc"].into_iter()
        .map(OsString::from).collect();
    let batch = preprocess::Config { executable: "internal".into(), args: args.clone() };
    let streamed = preprocess::Config { executable: "internal-stream".into(), args: args.clone() };
    let host = std::process::Command::new("cc").arg("--version").output().is_ok();

    for (label, eol) in [("lf", "\n"), ("crlf", "\r\n")] {
        std::fs::write(&root, format!(concat!(
            "int var\\{eol}iable = 1;{eol}",
            "int number = 1\\{eol}2;{eol}",
            "int total(void) {{ return var\\{eol}iable + number; }}{eol}",
        ), eol = eol)).unwrap();
        for (mode, config) in [("internal", &batch), ("internal-stream", &streamed)] {
            let result = check(p, Some(config));
            assert!(result.is_ok(), "{label} {mode}: {result:?}");
        }
        if host {
            let cc_pp = preprocess::Config {
                executable: "cc".into(),
                args: ["-E", "-P", "-std=c99", "-pedantic-errors", "-nostdinc"]
                    .into_iter().map(OsString::from).collect(),
            };
            let logical = preprocess::file(&root, &cc_pp).expect("GCC -E oracle");
            assert!(logical.contains("variable") && logical.contains("12"), "{logical}");
            assert!(!logical.contains("\\\n") && !logical.contains("\\\r"), "{logical}");
            let gcc_output = dir.join(format!("{label}-gcc.i"));
            std::fs::write(&gcc_output, logical).unwrap();
            assert!(check(gcc_output.to_str().unwrap(), None).is_ok(),
                "raw mode over GCC -E output must pass");
        }
    }

    std::fs::write(&root, concat!(
        "int f(void) {\n",
        "    return \\\n",
        "missing_name;\n",
        "}\n",
    )).unwrap();
    let batch_error = check(p, Some(&batch)).unwrap_err();
    let stream_error = check(p, Some(&streamed)).unwrap_err();
    assert_eq!(stream_error, batch_error, "batch/stream diagnostic parity");
    assert!(batch_error.contains(":3:1: error: undeclared identifier 'missing_name'"),
        "{batch_error}");
    assert!(batch_error.contains("missing_name;"), "{batch_error}");
    if host {
        let output = std::process::Command::new("cc")
            .args(["-std=c99", "-pedantic-errors", "-fsyntax-only"]).arg(&root)
            .output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(":3:1: error:"), "GCC oracle: {stderr}");
        assert!(stderr.contains("missing_name"), "GCC oracle: {stderr}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_decodes_many_escapes_and_matches_gcc_runtime() {
    use std::time::{SystemTime, UNIX_EPOCH};
    const COUNT: usize = 1024;
    let escaped = "\\n".repeat(COUNT);
    let zeros = "0".repeat(1024);
    let source = format!(concat!(
        "char many[] = \"{}\";\n",
        "unsigned char bytes[] = \"\\377\\0\\x{}1\\101\";\n",
        "char escaped[] = \"\\n\\x000000000000000041\\101\\0\\08\";\n",
        "int values(void) {{ char c = '\\377'; unsigned char u = '\\377'; return c + u + '\\x000041' + '\\0'; }}\n",
        "int main(void) {{ return many[{}] != 0 || many[{}] != 10 || bytes[0] != 255 || bytes[1] != 0 || bytes[2] != 1 || bytes[3] != 65 || bytes[4] != 0 || escaped[5] != '8'; }}\n",
    ), escaped, zeros, COUNT, COUNT - 1);
    let dir = std::env::temp_dir().join(format!(
        "mini-c-cli-escapes-{}-{}", std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("escapes.c");
    let p = path.to_str().unwrap();
    std::fs::write(&path, &source).unwrap();
    #[cfg(feature = "internal-cpp")]
    let internal = preprocess::Config {
        executable: "internal".into(),
        args: ["-E", "-std=c11", "-nostdinc"].into_iter().map(OsString::from).collect(),
    };
    #[cfg(feature = "internal-cpp")]
    let streamed = preprocess::Config {
        executable: "internal-stream".into(),
        args: internal.args.clone(),
    };
    let mut modes: Vec<(&str, Option<&preprocess::Config>)> = vec![("raw", None)];
    #[cfg(feature = "internal-cpp")]
    {
        modes.push(("internal", Some(&internal)));
        modes.push(("internal-stream", Some(&streamed)));
    }
    for (label, config) in modes {
        let result = check(p, config);
        assert!(result.is_ok(), "{label}: {result:?}");
    }
    if std::process::Command::new("cc").arg("--version").output().is_ok() {
        let external = preprocess::Config {
            executable: "cc".into(),
            args: ["-E", "-std=c11", "-nostdinc"].into_iter().map(OsString::from).collect(),
        };
        let result = check(p, Some(&external));
        assert!(result.is_ok(), "host cc: {result:?}");
        let exe = dir.join("gcc_oracle");
        let gcc = std::process::Command::new("cc")
            .args(["-std=c11", "-pedantic-errors"])
            .arg(&path).arg("-o").arg(&exe).output().unwrap();
        assert!(gcc.status.success(), "GCC oracle: {}",
            String::from_utf8_lossy(&gcc.stderr));
        let run = std::process::Command::new(&exe).output().unwrap();
        assert!(run.status.success(), "GCC oracle exited {:?}", run.status);
    }

    std::fs::write(&path, "int f(void) { return \"\\x\"; }\n").unwrap();
    let error = check(p, None).unwrap_err();
    assert!(error.contains(":1:") && error.contains("hex escape needs a digit"), "{error}");
    std::fs::write(&path, "int f(void) { return '\\400'; }\n").unwrap();
    let error = check(p, None).unwrap_err();
    assert!(error.contains(":1:")
        && error.contains("octal character escape exceeds supported byte value"), "{error}");
    std::fs::remove_dir_all(dir).unwrap();
}
