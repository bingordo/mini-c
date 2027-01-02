//! Standalone native ELF object emitter. Preprocessing is a driver operation,
//! never a parser side effect. The internal CPP is the default; --cpp=cc
//! selects the external compatibility fallback.
use mini_c_cranelift::{compile_source_diagnostic_with_mode, CompileError};
use mini_c_preprocess::{source_map::SourceMap, token_origins::TokenOrigins, diagnostic_render::render_diagnostic};
use mini_c_syntax::source::SourceFile;
use mini_c_syntax::diag::{Diagnostic, DiagnosticSeverity, ReportedDiagnostic, SourceWarningPolicy, WarningPolicy};
use mini_c_syntax::parser::{Parser,GnuExtensions};
use mini_c_syntax::stream::ItemSource;
use mini_c_sema::{Checker, Target};
use mini_c_preprocess::{self as preprocess, driver_options::CppOptions};
use std::{env, fs, path::Path, process::ExitCode};

struct Options {
    output: String,
    source: String,
    cpp: Option<preprocess::Config>,
    warnings: WarningPolicy,
    mode:GnuExtensions,
}

fn parse_options(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut args = args.into_iter();
    let mut cpp = CppOptions::default();
    let mut warnings = WarningPolicy::default();
    let mut mode=GnuExtensions::Disabled;
    let mut std_flag="-std=c11".to_owned();
    let mut output = None;
    let mut inputs = Vec::new();
    let mut end_options = false;
    while let Some(arg) = args.next() {
        if end_options {
            inputs.push(arg);
        } else if arg == "--" {
            end_options = true;
        } else if arg == "--emit-obj" {
            let name = args.next().ok_or("--emit-obj requires an output filename")?;
            if name.is_empty() || name.starts_with('-') {
                return Err("--emit-obj requires an output filename, not another option".into());
            }
            if output.replace(name).is_some() {
                return Err("--emit-obj requires exactly one output filename".into());
            }
        } else if arg.starts_with("-std=") {
            mode=GnuExtensions::from_std_flag(&arg)?;
            std_flag=arg;
        } else if arg.starts_with("-W") {
            warnings.apply_flag(&arg)?;
        } else if cpp.consume(&arg, &mut args)? {
            // Shared -I, -D, -U and --cpp options with the semantic checker.
        } else if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        } else {
            inputs.push(arg);
        }
    }
    if inputs.len() != 1 {
        return Err("expected exactly one input C source file".into());
    }
    let output = output.ok_or("missing --emit-obj OUTPUT.o")?;
    let mut cpp=cpp.finish()?;
    if let Some(config)=&mut cpp {
        config.args.push(std_flag.into());
    }
    Ok(Options {
        output,
        source: inputs.remove(0),
        cpp,
        warnings,
        mode,
    })
}

fn format_compiler_error(
    filename: &str, source: &str, preprocessed: bool, origins: &TokenOrigins, error: CompileError,
) -> String {
    match error {
        CompileError::Diagnostic(d) => {
            let map = preprocessed.then(|| SourceMap::from_preprocessed(source, filename));
            let file = SourceFile::new(filename, source);
            render_diagnostic(&file, map.as_ref(), origins, &d, &format!("error[{}]", d.code.as_str()), "")
        }
        CompileError::Backend(message) => format!("{filename}: error: {message}"),
    }
}

/// Run optional semantic warning checks without changing Cranelift's fast
/// no-warning compilation path. Rechecking source is intentional for this
/// transition; merging the pass into object compilation can remove the
/// additional parse later.
#[cfg(test)]
fn collect_semantic_warnings(
    source: &str, policy: &WarningPolicy
) -> Result<Vec<ReportedDiagnostic>, Diagnostic> {
    collect_semantic_warnings_mode(source,policy,GnuExtensions::Enabled)
}
fn collect_semantic_warnings_mode(source:&str,policy:&WarningPolicy,mode:GnuExtensions)->Result<Vec<ReportedDiagnostic>,Diagnostic> {
    if !policy.any_enabled() {
        return Ok(Vec::new());
    }
    let mut parser = Parser::new_with_spans(source).with_gnu_extensions(mode);
    let mut checker = Checker::new(Target::default())?;
    checker.set_warning_policy(policy.clone());
    checker.set_pack_policy(mini_c_syntax::pack::SourcePackPolicy::from_preprocessed(source));
    while let Some(item) = parser.next_item()? {
        checker.check_item(item)?;
    }
    checker.finish_translation_unit()?;
    Ok(checker.take_warnings())
}

/// Format source-located semantic warnings and report whether -Werror
/// prevents writing an object file. Keep formatting independently testable
/// so header-origin and raw-column regressions do not depend on stderr.
#[cfg(test)]
fn format_semantic_warnings(
    filename: &str, source: &str, preprocessed: bool, policy: &WarningPolicy,
) -> Result<(Vec<String>, bool), Diagnostic> {
    let source_warnings = SourceWarningPolicy::from_preprocessed(source);
    format_semantic_warnings_mode(
        filename, source, preprocessed, &TokenOrigins::default(), policy, &source_warnings,
        GnuExtensions::Enabled,
    )
}
fn format_semantic_warnings_mode(
    filename: &str, source: &str, preprocessed: bool, origins: &TokenOrigins,
    warnings: &WarningPolicy, source_warnings: &SourceWarningPolicy, mode: GnuExtensions,
) -> Result<(Vec<String>, bool), Diagnostic> {
    let producer_policy = source_warnings.producer_policy(warnings);
    let reports = collect_semantic_warnings_mode(source, &producer_policy, mode)?;
    // No source map or location index is needed for the common no-warning case.
    if reports.is_empty() {
        return Ok((Vec::new(), false));
    }
    let source_file = SourceFile::new(filename, source);
    let map = preprocessed.then(|| SourceMap::from_preprocessed(source, filename));
    let mut failed = false;
    let mut messages = Vec::new();
    for report in reports {
        let Some(severity) = source_warnings.resolve(warnings, &report) else { continue; };
        let label = match severity {
            DiagnosticSeverity::Warning => "warning",
            DiagnosticSeverity::Error => { failed = true; "error" },
            DiagnosticSeverity::Note => "note",
        };
        messages.push(render_diagnostic(&source_file, map.as_ref(), origins, &report.diagnostic, label,
            &format!(" [-W{}]", report.warning_group.unwrap_or("unknown"))));
    }
    Ok((messages, failed))
}

/// Print semantic warnings, retaining the fast path when none are enabled.
fn emit_semantic_warnings(
    filename: &str, source: &str, preprocessed: bool, origins: &TokenOrigins,
    warnings: &WarningPolicy, source_warnings: &SourceWarningPolicy, mode:GnuExtensions
) -> Result<bool, Diagnostic> {
    let (messages, failed) = format_semantic_warnings_mode(
        filename, source, preprocessed, origins, warnings, source_warnings, mode,
    )?;
    for message in messages {
        eprintln!("{message}");
    }
    Ok(failed)
}

fn main() -> ExitCode {
    let opts = match parse_options(env::args().skip(1)) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("{e}");
            eprintln!(
                "usage: mini-c-cranelift --emit-obj OUTPUT.o \
                 [--cpp=internal|--cpp=cc|--cpp=none|--cpp=clang|--cpp=<path>] \
                 [-std=c11|-std=gnu11] [-I dir] [-DNAME=value] [-UNAME] [--cpp-arg=<arg>] [-Wall|-Wextra|-Werror|-Wno-*] INPUT.c"
            );
            return ExitCode::FAILURE;
        }
    };
    compile_to_object(&opts)
}

/// Reject output paths that refer to the input file itself. On Unix,
/// comparing device and inode also catches hard links and symlink aliases.
fn output_aliases_source(source: &str, output: &str) -> bool {
    let (Ok(input), Ok(destination)) = (fs::metadata(source), fs::metadata(output)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        input.dev() == destination.dev() && input.ino() == destination.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (input, destination);
        match (fs::canonicalize(source), fs::canonicalize(output)) {
            (Ok(input_path), Ok(output_path)) => input_path == output_path,
            _ => false,
        }
    }
}

/// Compile the selected C source and write an object only after all enabled
/// semantic diagnostics have passed the configured warning policy.
fn compile_to_object(opts: &Options) -> ExitCode {
    if output_aliases_source(&opts.source, &opts.output) {
        eprintln!("{}: refusing to overwrite C input source {}", opts.output, opts.source);
        return ExitCode::FAILURE;
    }
    let source = match &opts.cpp {
        Some(config) => preprocess::file_with_warning_policy(Path::new(&opts.source), config)
            .map_err(|e| e.to_string()),
        None => fs::read_to_string(&opts.source).map(|text| {
            let policy = SourceWarningPolicy::from_preprocessed(&text);
            (text, TokenOrigins::default(), policy)
        }).map_err(|e| e.to_string()),
    };
    let (source, origins, source_warnings) = match source {
        Ok(source) => source,
        Err(e) => {
            eprintln!("{}: {e}", opts.source);
            return ExitCode::FAILURE;
        }
    };
    // A promoted warning should reject the translation unit before native
    // code generation. Without enabled semantic groups, this is a no-op and
    // preserves the ordinary fast compilation path.
    match emit_semantic_warnings(
        &opts.source, &source, opts.cpp.is_some(), &origins, &opts.warnings,
        &source_warnings, opts.mode,
    ) {
        Ok(true) => return ExitCode::FAILURE,
        Ok(false) => {}
        Err(error) => {
            // The warning checker reads the same preprocessed input as
            // codegen, so its failures need the same #line origin mapping.
            eprintln!("{}", format_compiler_error(
                &opts.source, &source, opts.cpp.is_some(), &origins,
                CompileError::Diagnostic(error),
            ));
            return ExitCode::FAILURE;
        }
    }

    match compile_source_diagnostic_with_mode(&source,opts.mode) {
        Ok(bytes) => match fs::write(&opts.output, bytes) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => { eprintln!("{}: {e}", opts.output); ExitCode::FAILURE }
        },
        Err(error) => {
            eprintln!("{}", format_compiler_error(
                &opts.source, &source, opts.cpp.is_some(), &origins, error,
            ));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
