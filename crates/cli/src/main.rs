use mini_c_preprocess::{self as preprocess, source_map::SourceMap};
use mini_c_sema::{Checker, Target};
use mini_c_syntax::parser::{Parser,GnuExtensions};
use mini_c_syntax::diag::{DiagnosticSeverity, SourcePolicies, WarningPolicy};
use mini_c_syntax::pack::SourcePackPolicy;
use mini_c_syntax::source::SourceFile;
use mini_c_syntax::stream::ItemSource;
use std::cell::OnceCell;
use std::env;
use std::fs;
use std::path::Path;
use std::process::ExitCode;

#[cfg(test)]
thread_local! {
    static SOURCE_MAP_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_source_map_builds() {
    SOURCE_MAP_BUILDS.with(|builds| builds.set(0));
}

#[cfg(test)]
fn source_map_builds() -> usize {
    SOURCE_MAP_BUILDS.with(|builds| builds.get())
}

#[cfg(test)]
thread_local! {
    static RAW_POLICY_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_raw_policy_builds() {
    RAW_POLICY_BUILDS.with(|builds| builds.set(0));
}

#[cfg(test)]
fn raw_policy_builds() -> usize {
    RAW_POLICY_BUILDS.with(|builds| builds.get())
}

fn build_raw_source_policies(source: &str) -> SourcePolicies {
    #[cfg(test)]
    RAW_POLICY_BUILDS.with(|builds| builds.set(builds.get() + 1));
    SourcePolicies::from_preprocessed(source)
}

fn build_source_map(source: &str, path: &str) -> SourceMap {
    #[cfg(test)]
    SOURCE_MAP_BUILDS.with(|builds| builds.set(builds.get() + 1));
    SourceMap::from_preprocessed(source, path)
}

/// Diagnostic-only location index for preprocessed text. Most compilations
/// succeed without diagnostics, so defer its construction until a diagnostic
/// actually needs a line-marker lookup.
struct LazySourceMap<'a> {
    enabled: bool,
    source: &'a str,
    path: &'a str,
    map: OnceCell<SourceMap>,
}

impl<'a> LazySourceMap<'a> {
    fn new(enabled: bool, source: &'a str, path: &'a str) -> Self {
        Self { enabled, source, path, map: OnceCell::new() }
    }

    fn get(&self) -> Option<&SourceMap> {
        self.enabled.then(|| self.map.get_or_init(|| build_source_map(self.source, self.path)))
    }
}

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
    check_with_target_mode(path,cpp,warnings,mode,Target::default())
}

fn check_with_target_mode(path:&str,cpp:Option<&preprocess::Config>,warnings:&WarningPolicy,mode:GnuExtensions,target:Target)->Result<(),String>{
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
    let (source, origins, source_warnings, source_pack) = match cpp {
        Some(config) => {
            let (source, origins, source_warnings) =
                preprocess::file_with_warning_policy(Path::new(path), config)
                    .map_err(|e| format!("{path}: {e}"))?;
            let source_pack = SourcePackPolicy::from_preprocessed(&source);
            (source, origins, source_warnings, source_pack)
        }
        None => {
            let source = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let (source_warnings, source_pack) =
                build_raw_source_policies(&source).into_parts();
            (source, Default::default(), source_warnings, source_pack)
        }
    };
    let file = SourceFile::new(path, &source);
    let map = LazySourceMap::new(cpp.is_some(), &source, path);
    let mut parser = Parser::new_with_spans(&source).with_gnu_extensions(mode);
    let mut checker = Checker::new(target)
        .map_err(|error| render_diagnostic(&file, map.get(), &origins, &error, "error", ""))?;
    checker.set_warning_policy(source_warnings.producer_policy(warnings));
    checker.set_pack_policy(source_pack);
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
                        eprintln!("{}", render_diagnostic(&file, map.get(), &origins, &warning.diagnostic, level,
                            &format!(" [-W{}]", warning.warning_group.unwrap_or("unknown"))));
                    }
                }
            },
            Ok(None) => return if let Err(error) = checker.finish_translation_unit() {
                Err(render_diagnostic(&file, map.get(), &origins, &error, "error", ""))
            } else if warning_failed {
                Err(format!("{path}: warnings treated as errors"))
            } else { Ok(()) },
            Err(error) => {
                return Err(render_diagnostic(&file, map.get(), &origins, &error, "error", ""));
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
    check_recovering_mode(path,cpp,max_errors,&WarningPolicy::default(),GnuExtensions::Enabled)
}
fn check_recovering_mode(path:&str,cpp:Option<&preprocess::Config>,max_errors:usize,warnings:&WarningPolicy,mode:GnuExtensions)->Result<(),String>{
    if let Some(config) = cpp {
        if config.executable == std::ffi::OsStr::new("internal-stream") {
            if warnings.any_enabled() {
                return Err("warnings are not yet supported with --cpp=internal-stream".into());
            }
            #[cfg(feature = "internal-cpp")]
            return stream_check::check(path, config, Some(max_errors),mode);
            #[cfg(not(feature = "internal-cpp"))]
            return Err("internal-stream requires --features internal-cpp".into());
        }
    }
    let (source, origins, source_warnings, source_pack) = match cpp {
        Some(config) => {
            let (source, origins, source_warnings) =
                preprocess::file_with_warning_policy(Path::new(path), config)
                    .map_err(|e| format!("{path}: {e}"))?;
            let source_pack = SourcePackPolicy::from_preprocessed(&source);
            (source, origins, source_warnings, source_pack)
        }
        None => {
            let source = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let (source_warnings, source_pack) =
                build_raw_source_policies(&source).into_parts();
            (source, Default::default(), source_warnings, source_pack)
        }
    };
    let file = SourceFile::new(path, &source);
    let map = LazySourceMap::new(cpp.is_some(), &source, path);
    let mut parser = Parser::new_with_spans(&source).with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default()).expect("valid default target");
    checker.set_pack_policy(source_pack);
    checker.set_warning_policy(source_warnings.producer_policy(warnings));
    let errors = mini_c_sema::diagnose_stream_recovering(
        &mut parser, &mut checker, max_errors,
    );
    let mut warning_failed = false;
    for warning in checker.take_warnings() {
        if let Some(severity) = source_warnings.resolve(warnings, &warning) {
            let level = match severity {
                DiagnosticSeverity::Error => { warning_failed = true; "error" }
                DiagnosticSeverity::Warning => "warning",
                DiagnosticSeverity::Note => "note",
            };
            eprintln!("{}", render_diagnostic(&file, map.get(), &origins, &warning.diagnostic,
                level, &format!(" [-W{}]", warning.warning_group.unwrap_or("unknown"))));
        }
    }
    if errors.is_empty() {
        return if warning_failed { Err(format!("{path}: warnings treated as errors")) }
            else { Ok(()) };
    }
    Err(errors.into_iter().map(|error| {
        render_diagnostic(&file, map.get(), &origins, &error, &format!("error[{}]", error.code.as_str()), "")
    }).collect::<Vec<_>>().join("\n"))
}

fn usage() {
    eprintln!(
        "usage: mini-c check [--cpp=internal|--cpp=internal-stream|--cpp=cc|--cpp=none|--cpp=clang|--cpp=<path>] \
         [-I<dir>|-I <dir>] [-D<name>[=<value>]|-D <name>[=<value>]] \
         [-U<name>|-U <name>] [--cpp-arg=<arg>] \
         [-std=c11|-std=gnu11] [--max-errors=<N; 0 = unlimited>] [-w|-Wall|-Wextra|-Werror|-Wno-*] [--] <file.c> [file.c ...]"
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
}

fn parse_options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut args = args.into_iter();
    if args.next().as_deref() != Some("check") {
        return Err("expected 'check' subcommand".into());
    }
    let mut cpp = preprocess::driver_options::CppOptions::default();
    let mut paths = Vec::new();
    let mut max_errors = None;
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
        } else if let Some(value) = arg.strip_prefix("--max-errors=") {
            match value.parse::<usize>() {
                Ok(0) => max_errors = Some(usize::MAX),
                Ok(n) => max_errors = Some(n),
                _ => return Err("--max-errors requires a nonnegative integer".into()),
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
        config.args.push(std_flag.into());
    }
    Ok(Options { cpp, max_errors, warnings, mode, paths })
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
    let mut failed = false;
    for path in options.paths {
        let result = match options.max_errors {
            Some(limit) => check_recovering_mode(&path, options.cpp.as_ref(), limit,
                &options.warnings, options.mode),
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
