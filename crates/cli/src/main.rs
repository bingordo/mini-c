use mini_c_preprocess::{self as preprocess, source_map::SourceMap};
use mini_c_sema::{Checker, Target};
use mini_c_syntax::parser::{Parser,GnuExtensions};
use mini_c_syntax::diag::{DiagnosticSeverity, SourceWarningPolicy, WarningPolicy};
use mini_c_syntax::source::SourceFile;
use mini_c_syntax::stream::ItemSource;
use std::env;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

#[cfg(feature = "internal-cpp")]
mod stream_check;

#[cfg(test)]
fn check(path: &str, cpp: Option<&preprocess::Config>) -> Result<(), String> {
    check_with_policy(path, cpp, &WarningPolicy::default())
}

use preprocess::diagnostic_render::render_diagnostic;

#[cfg(test)]
fn check_with_policy(
    path: &str, cpp: Option<&preprocess::Config>, warnings: &WarningPolicy
) -> Result<(), String> {
    check_with_mode(path,cpp,warnings,GnuExtensions::Enabled)
}

fn check_with_mode(path:&str,cpp:Option<&preprocess::Config>,warnings:&WarningPolicy,mode:GnuExtensions)->Result<(),String>{
    if let Some(config) = cpp {
        if config.executable == std::ffi::OsStr::new("internal-stream") {
            if warnings.any_enabled() {
                return Err("warnings are not yet supported with --cpp=internal-stream".into());
            }
            #[cfg(feature = "internal-cpp")]
            return stream_check::check(path, config, None,mode);
            #[cfg(not(feature = "internal-cpp"))]
            return Err("internal-stream requires --features internal-cpp".into());
        }
    }
    let (source, origins, source_warnings) = match cpp {
        Some(config) => preprocess::file_with_warning_policy(Path::new(path), config)
            .map_err(|e| format!("{path}: {e}"))?,
        None => {
            let source = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let policy = SourceWarningPolicy::from_preprocessed(&source);
            (source, Default::default(), policy)
        },
    };
    let file = SourceFile::new(path, &source);
    let map = cpp.map(|_| SourceMap::from_preprocessed(&source, path));
    let mut parser = Parser::new_with_spans(&source).with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default()).expect("valid default target");
    checker.set_warning_policy(source_warnings.producer_policy(warnings));
    let mut warning_failed = false;
    loop {
        // The checker only retains symbol/type state, not completed function ASTs.
        let checked = parser.next_item().and_then(|item| {
            item.map(|item| checker.check_item(item)).transpose()
        });
        match checked {
            Ok(Some(_)) => {
                for warning in checker.take_warnings() {
                    if let Some(severity) = source_warnings.resolve(warnings, &warning) {
                        let level = match severity {
                            DiagnosticSeverity::Error => {
                                warning_failed = true;
                                "error"
                            }
                            DiagnosticSeverity::Warning => "warning",
                            DiagnosticSeverity::Note => "note",
                        };
                        eprintln!("{}", render_diagnostic(&file, map.as_ref(), &origins, &warning.diagnostic, level,
                            &format!(" [-W{}]", warning.warning_group.unwrap_or("unknown"))));
                    }
                }
            },
            Ok(None) => return if let Err(error) = checker.finish_translation_unit() {
                Err(render_diagnostic(&file, map.as_ref(), &origins, &error, "error", ""))
            } else if warning_failed {
                Err(format!("{path}: warnings treated as errors"))
            } else { Ok(()) },
            Err(error) => {
                return Err(render_diagnostic(&file, map.as_ref(), &origins, &error, "error", ""));
            }
        }
    }
}

/// Opt-in multi-error checking: each item is checked transactionally and
/// unsuccessful items do not poison later typedef or semantic symbol state.
#[cfg(test)]
fn check_recovering(
    path: &str, cpp: Option<&preprocess::Config>, max_errors: usize
) -> Result<(), String> {
    check_recovering_mode(path,cpp,max_errors,GnuExtensions::Enabled)
}
fn check_recovering_mode(path:&str,cpp:Option<&preprocess::Config>,max_errors:usize,mode:GnuExtensions)->Result<(),String>{
    if let Some(config) = cpp {
        if config.executable == std::ffi::OsStr::new("internal-stream") {
            #[cfg(feature = "internal-cpp")]
            return stream_check::check(path, config, Some(max_errors),mode);
            #[cfg(not(feature = "internal-cpp"))]
            return Err("internal-stream requires --features internal-cpp".into());
        }
    }
    let (source, origins) = match cpp {
        Some(config) => preprocess::file_with_origins(Path::new(path), config)
            .map_err(|e| format!("{path}: {e}"))?,
        None => (fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?, Default::default()),
    };
    let file = SourceFile::new(path, &source);
    let map = cpp.map(|_| SourceMap::from_preprocessed(&source, path));
    let mut parser = Parser::new_with_spans(&source).with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default()).expect("valid default target");
    let errors = mini_c_sema::diagnose_stream_recovering(
        &mut parser, &mut checker, max_errors,
    );
    if errors.is_empty() { return Ok(()); }
    Err(errors.into_iter().map(|error| {
        render_diagnostic(&file, map.as_ref(), &origins, &error, &format!("error[{}]", error.code.as_str()), "")
    }).collect::<Vec<_>>().join("\n"))
}

// Stream syntax or checked items without retaining a translation-unit tree.
fn dump_ast(path: &str, cpp: Option<&preprocess::Config>, mode: GnuExtensions, checked: bool, out: &mut impl Write) -> Result<(), String> {
    let (source, origins) = match cpp {
        Some(config) => preprocess::file_with_origins(Path::new(path), config)
            .map_err(|e| format!("{path}: {e}"))?,
        None => (fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?, Default::default()),
    };
    let file = SourceFile::new(path, &source);
    let map = cpp.map(|_| SourceMap::from_preprocessed(&source, path));
    let mut parser = Parser::new_with_spans(&source).with_gnu_extensions(mode);
    let io_error = |e: std::io::Error| format!("AST dump: {e}");
    let mut checker = checked.then(|| Checker::new(Target::default()).expect("valid default target"));
    if checked { mini_c_sema::ast_dump::dump_header(out) } else { mini_c_syntax::ast_dump::dump_header(out) }.map_err(io_error)?;
    while let Some(item) = parser.next_item().map_err(|error| {
        render_diagnostic(&file, map.as_ref(), &origins, &error, "error", "")
    })? {
        if let Some(checker) = &mut checker {
            let item = checker.check_item(item).map_err(|error| render_diagnostic(&file, map.as_ref(), &origins, &error, "error", ""))?;
            mini_c_sema::ast_dump::dump_item(out, &item).map_err(io_error)?;
        } else { mini_c_syntax::ast_dump::dump_item(out, &item).map_err(io_error)?; }
    }
    if let Some(checker) = &mut checker { checker.finish_translation_unit().map_err(|error| render_diagnostic(&file, map.as_ref(), &origins, &error, "error", ""))?; }
    out.flush().map_err(io_error)
}

fn usage() {
    eprintln!(
        "usage: mini-c check [--cpp=internal|--cpp=internal-stream|--cpp=cc|--cpp=none|--cpp=clang|--cpp=<path>] \
         [-I<dir>|-I <dir>] [-D<name>[=<value>]|-D <name>[=<value>]] \
         [-U<name>|-U <name>] [--cpp-arg=<arg>] \
         [-std=c11|-std=gnu11] [--dump-ast FILE] [--ast-stage=syntax|checked] [--max-errors=<positive integer>] [-w|-Wall|-Wextra|-Werror|-Wno-*] [--] <file.c> [file.c ...]"
    );
}

/// Parsed driver options. Argument collection is deliberately separate from
/// spawning a preprocessor so unit tests can check the exact argument vector.
#[derive(Debug)]
struct Options {
    cpp: Option<preprocess::Config>,
    max_errors: Option<usize>,
    warnings: WarningPolicy,
    mode:GnuExtensions,
    paths: Vec<String>,
    ast_dump: Option<String>,
    ast_checked: bool,
}

fn parse_options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut args = args.into_iter();
    if args.next().as_deref() != Some("check") {
        return Err("expected 'check' subcommand".into());
    }
    let mut cpp = preprocess::driver_options::CppOptions::default();
    let mut paths = Vec::new();
    let mut max_errors = None;
    let mut ast_dump = None;
    let mut ast_stage = None;
    let mut warnings = WarningPolicy::default();
    let mut mode=GnuExtensions::Disabled;
    let mut std_flag="-std=c11".to_owned();
    let mut end_options = false;
    while let Some(arg) = args.next() {
        if end_options {
            paths.push(arg);
            continue;
        }
        if arg == "--" {
            end_options = true;
        } else if let Some(stage) = arg.strip_prefix("--ast-stage=") {
            if ast_stage.is_some() { return Err("duplicate --ast-stage".into()); }
            ast_stage = Some(match stage { "syntax" => false, "checked" => true, _ => return Err("expected --ast-stage=syntax|checked".into()) });
        } else if arg == "--dump-ast" {
            if ast_stage.is_some() && ast_dump.is_none() { return Err("--ast-stage requires --dump-ast".into()); }
    if ast_dump.is_some() { return Err("duplicate --dump-ast".into()); }
            ast_dump = Some(args.next().ok_or("missing --dump-ast file")?);
        } else if let Some(value) = arg.strip_prefix("--max-errors=") {
            match value.parse::<usize>() {
                Ok(n) if n > 0 => max_errors = Some(n),
                _ => return Err("--max-errors requires a positive integer".into()),
            }
        } else if arg == "-w" || arg.starts_with("-W") {
            warnings.apply_flag(&arg)?;
        } else if cpp.consume(&arg, &mut args)? {
            // Recognized preprocessor option, with any split argument consumed.
        } else if arg.starts_with("-std=") {
            mode=GnuExtensions::from_std_flag(&arg)?;
            std_flag=arg;
        } else if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        } else {
            paths.push(arg);
        }
    }
    if paths.is_empty() { return Err("no input files provided".into()); }
    let mut cpp = cpp.finish()?;
    if let Some(config)=&mut cpp {
        if config.executable!="internal" && config.executable!="internal-stream" {config.args.push(std_flag.into());}
    }
    if ast_dump.is_some() {
        if paths.len() != 1 || max_errors.is_some() || warnings.any_enabled() {
            return Err("--dump-ast requires one input and no recovery or warning options".into());
        }
        if cpp.as_ref().is_some_and(|c| c.executable == "internal-stream") {
            return Err("--dump-ast does not yet support --cpp=internal-stream".into());
        }
    }
    Ok(Options { cpp, max_errors, warnings, mode, paths, ast_dump, ast_checked: ast_stage.unwrap_or(false) })
}

fn main() -> ExitCode {
    // Diagnostic-only command: no source input, parsing, or external CPP.
    if env::args().nth(1).as_deref() == Some("dump-predefined") {
        #[cfg(feature = "internal-cpp")]
        {
            let args: Vec<_> = env::args_os().skip(2).collect();
            return match preprocess::internal_rcc::predefined_macro_dump(&args) {
                Ok(dump) => { print!("{dump}"); ExitCode::SUCCESS }
                Err(error) => { eprintln!("{error}"); ExitCode::FAILURE }
            };
        }
        #[cfg(not(feature = "internal-cpp"))]
        {
            eprintln!("dump-predefined requires --features internal-cpp");
            return ExitCode::FAILURE;
        }
    }
    let options = match parse_options(env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}");
            usage();
            return ExitCode::FAILURE;
        }
    };
    if let Some(output) = &options.ast_dump {
        // create_new prevents accidental truncation of the input (including aliases).
        let result = fs::OpenOptions::new().write(true).create_new(true).open(output)
            .map_err(|e| format!("{output}: {e}"))
            .and_then(|file| {
                let mut writer = BufWriter::new(file);
                let result = dump_ast(&options.paths[0], options.cpp.as_ref(), options.mode, options.ast_checked, &mut writer);
                drop(writer);
                if result.is_err() { let _ = fs::remove_file(output); }
                result
            });
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => { eprintln!("{error}"); ExitCode::FAILURE }
        };
    }
    let mut failed = false;
    for path in options.paths {
        let result = match options.max_errors {
            Some(limit) => {
                if options.warnings.any_enabled()
                {
                    Err("warning analyses are not supported with --max-errors yet".into())
                } else {
                    check_recovering_mode(&path, options.cpp.as_ref(), limit,options.mode)
                }
            },
            None => check_with_mode(&path, options.cpp.as_ref(), &options.warnings,options.mode),
        };
        if let Err(error) = result {
            eprintln!("{error}");
            failed = true;
        }
    }
    if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}


#[cfg(test)]
#[path = "tests.rs"]
mod tests;
