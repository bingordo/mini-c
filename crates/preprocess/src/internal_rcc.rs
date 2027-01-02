//! Experimental, independently hosted C99 preprocessor adapter.
//!
//! This is NOT a dependency of Mini-C's lexer/parser/sema. It consumes the
//! expanded preprocessing tokens of the Mini-C engine and converts them back to
//! token-separated C text for Mini-C's unchanged, standalone parser.
//! The adapter is feature gated pending GCC/Clang differential validation.
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::Arc};

use mini_c_pp_engine::diagnostics::Level;
use mini_c_pp_engine::lexer::PpTokenKind;
use mini_c_pp_engine::session::{Arch, DataModel, Endianness, Environment, Os, Session, TargetTriple};

// Both adapters snapshot traces while the source map is still live.
macro_rules! capture_expansion {
    ($context:expr, $map:expr, $index:expr, $cache:expr) => {{
        let context = $context;
        let map = $map;
        let index = $index;
        let frame_cache = &mut $cache;
    let mut frame = context.output_traces().get(index).and_then(Option::as_ref);
    let mut pending = Vec::new();
    let mut parent = None;
    while let Some(current) = frame {
        let key = Arc::as_ptr(current);
        if let Some(cached) = frame_cache.get(&key) {
            parent = Some(Arc::clone(cached));
            break;
        }
        pending.push((key, current));
        frame = current.parent.as_ref();
    }
    let site = |frame: &mini_c_pp_engine::expand::ExpansionFrame, definition: bool| {
        let span = if definition { frame.definition } else { frame.invocation };
        if span.file.0 == u32::MAX { return None; }
        let physical = map.file(span.file);
        let raw = physical.source_slice(span.lo.0 as usize..span.hi.0 as usize)?;
        let logical = mini_c_pp_engine::lexer::strip_line_splices(raw);
        let (start_rel, end_rel) = crate::token_origins::logical_physical_bounds(raw, logical.len());
        let start = span.lo.0 as usize + start_rel;
        let end = span.lo.0 as usize + end_rel;
        let mut logical_span = span;
        logical_span.lo.0 = u32::try_from(start).ok()?;
        logical_span.hi.0 = u32::try_from(end).ok()?;
        let logical_file = context.line_overrides.effective_file(&map, span.file, logical_span.lo);
        let (source, start, end) = physical.source_origin(start..end)?;
        Some(SourceSite {
            file: Arc::from(map.file(logical_file).name.to_string_lossy().as_ref()),
            line: context.line_overrides.effective_line(&map, span.file, logical_span.lo) as usize,
            source, start, end,
        })
    };
    for (key, current) in pending.into_iter().rev() {
        if let Some(invocation) = site(current, false) {
            let converted = Arc::new(MacroOrigin {
    name: Arc::from(context.session.interner.get(current.name)),
    invocation,
    definition: site(current, true),
    parent,
            });
            frame_cache.insert(key, Arc::clone(&converted));
            parent = Some(converted);
        }
    }
    parent

    }};
}

#[path = "internal_rcc_stream.rs"]
pub mod stream;

#[path = "parser_tokens.rs"]
mod parser_tokens;
pub use parser_tokens::CppTokens;

/// C preprocessing with a source-location-preserving text adapter.
///
/// The caller passes the same OS arguments used by the external frontend:
/// -E, -std=<standard>, -I<path>, -D<name>[=<value>] and -U<name>. Unknown
/// flags fail closed. This function never launches an external C preprocessor
/// or shell.
fn options_from_args(args: &[std::ffi::OsString]) -> Result<mini_c_pp_engine::session::Options, String> {
    let mut opts = mini_c_pp_engine::session::Options::default();
    // Hosted-mode include discovery is done by the adapter, not by
    // mini_c_pp_engine::session::Options::default(): the latter intentionally starts
    // with no system include roots. Keep user -isystem directories ahead
    // of the discovered target/host defaults.
    let mut no_stdinc = false;
    let mut wasm32_target = false;
    let mut gnu_dialect = None;
    // GCC applies -D and -U in command-line order. The pinned rcc Options
    // instead processes every -D before every -U, so normalize each name to
    // its final operation before passing it into the independent engine.
    // The outer Option distinguishes undef from a valueless -DNAME.
    let mut macro_actions: BTreeMap<String, Option<Option<String>>> = BTreeMap::new();
    let mut args = args.iter();
    while let Some(raw) = args.next() {
        let raw = raw.to_str().ok_or("internal preprocessor needs UTF-8 option values")?;
        // GCC accepts both attached and separate operands for these options.
        // Normalize once here: batch and streaming CPP share this parser.
        // Never consume a subsequent flag as a missing operand.
        let normalized;
        let arg = if matches!(raw, "-I" | "-D" | "-U" | "-isystem" | "--sysroot") {
            let value = args.next()
                .ok_or_else(|| format!("internal {raw} requires an operand"))?
                .to_str().ok_or("internal preprocessor needs UTF-8 option values")?;
            if value.is_empty() || value.starts_with('-') {
                return Err(format!("internal {raw} requires a nonempty operand"));
            }
            normalized = if raw == "--sysroot" {
                format!("--sysroot={value}")
            } else {
                format!("{raw}{value}")
            };
            normalized.as_str()
        } else {
            raw
        };
        if arg == "-E" {
            continue;
        }
        if let Some(standard) = arg.strip_prefix("-std=") {
            gnu_dialect = Some(standard.starts_with("gnu"));
            opts.language_standard = match standard {
                "c99" | "gnu99" => mini_c_pp_engine::session::LanguageStandard::C99,
                "c11" | "gnu11" => mini_c_pp_engine::session::LanguageStandard::C11,
                "c17" | "gnu17" | "c18" | "gnu18" => mini_c_pp_engine::session::LanguageStandard::C17,
                _ => return Err(format!(
                    "unsupported internal preprocessor option {arg:?}; use --cpp=cc for this switch"
                )),
            };
            continue;
        }
        if let Some(arch @ ("x86_64" | "aarch64")) = arg.strip_prefix("--cpp-target=") {
            opts.target = mini_c_pp_engine::session::TargetInfo::from_triple(
                &TargetTriple::new(format!("{arch}-unknown-linux-gnu")),
            ).map_err(|error| error.to_string())?;
            wasm32_target = false;
            continue;
        }
        if let Some(isa @ ("rv64i" | "rv64izmmul" | "rv64im" | "rv64izba")) = arg.strip_prefix("--cpp-target=") {
            // The pinned target library has no RISC-V variant. Use its LP64
            // layout with a preprocessing-only triple; predefined installation
            // recognizes this triple instead of the placeholder architecture.
            opts.target = mini_c_pp_engine::session::TargetInfo::baseline();
            opts.target.triple = TargetTriple::new(format!("{isa}-unknown-none"));
            opts.target.os = Os::None;
            opts.target.env = Environment::Unknown;
            wasm32_target = false;
            continue;
        }
        if arg == "--cpp-target=wasm32" {
            opts.target = mini_c_pp_engine::session::TargetInfo::baseline();
            // The reused rcc frontend currently has no Wasm architecture
            // variant. Its target layout and OS are public data: configure
            // the exact ILP32 C sizes here and suppress the temporary i386
            // predefine after installation. This target is preprocessing-only;
            // it never authorizes rcc native codegen for wasm32.
            let target=&mut opts.target;
            target.triple=TargetTriple::new("wasm32-unknown-unknown");
            target.arch=Arch::I386;
            target.os=Os::None;
            target.env=Environment::Unknown;
            target.data_model=DataModel::Ilp32;
            target.pointer_width=32;
            target.endianness=Endianness::Little;
            target.layouts.pointer.size=4;
            target.layouts.pointer.align=4;
            target.layouts.long.size=4;
            target.layouts.long.align=4;
            target.layouts.builtin_va_list.size=4;
            target.layouts.builtin_va_list.align=4;
            target.llvm_data_layout="e-m:e-p:32:32-i64:64-n32:64-S128";
            wasm32_target=true;
            continue;
        }
        if arg == "-nostdinc" {
            no_stdinc = true;
            continue;
        }
        if let Some(dir) = arg.strip_prefix("--sysroot=") {
            if dir.is_empty() {
                return Err("internal --sysroot requires a directory".into());
            }
            opts.sysroot = Some(PathBuf::from(dir));
            continue;
        }
        if let Some(dir) = arg.strip_prefix("-isystem") {
            if dir.is_empty() {
                return Err("internal -isystem requires a directory".into());
            }
            opts.system_include_paths.push(PathBuf::from(dir));
            continue;
        }
        if let Some(dir) = arg.strip_prefix("-I") {
            if dir.is_empty() { return Err("internal -I requires a directory".into()); }
            opts.include_paths.push(PathBuf::from(dir));
        } else if let Some(definition) = arg.strip_prefix("-D") {
            if definition.is_empty() { return Err("internal -D requires a macro name".into()); }
            let (name, value) = match definition.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (definition, None),
            };
            if !c_identifier(name) {
                return Err(format!("invalid internal macro name: {name}"));
            }
            macro_actions.insert(name.to_owned(), Some(value));
        } else if let Some(name) = arg.strip_prefix("-U") {
            if !c_identifier(name) {
                return Err(format!("invalid internal undef name: {name}"));
            }
            macro_actions.insert(name.to_owned(), None);
        } else {
            return Err(format!(
                "unsupported internal preprocessor option {arg:?}; use --cpp=cc for this switch"
            ));
        }
    }
    if !no_stdinc {
        opts.auto_system_include_paths = true;
    }
    // Linux hosted headers use GNU named variadic macros. Allow the
    // extension in explicit GNU modes, or for the default hosted invocation
    // with _GNU_SOURCE defined. Explicit ISO modes retain strict behavior.
    opts.gnu_named_variadic = gnu_dialect.unwrap_or_else(|| {
        macro_actions.get("_GNU_SOURCE").is_some_and(Option::is_some)
    });
    for (name, action) in macro_actions {
        match action {
            Some(value) => opts.cli_defines.push((name, value)),
            None => opts.cli_undefines.push(name),
        }
    }

    if wasm32_target {
        // rcc has not added Arch::Wasm32 yet: remove the temporary i386
        // target spelling so source sees no contradictory host predefines.
        opts.cli_undefines.push("__i386__".into());
    }
    Ok(opts)
}

use crate::token_origins::{MacroOrigin, SourceSite, TokenOrigin, TokenOrigins};
use mini_c_syntax::diag::{SourceWarningPolicy, SourceWarningSetting};
use mini_c_pp_engine::{DiagnosticPragmaEvent, PackPragmaEvent};

/// Dump the actual initial macro inventory without reading a translation unit.
/// Dynamic builtins use an explicit sentinel rather than a fabricated value.
pub fn predefined_macro_dump(args: &[std::ffi::OsString]) -> Result<String, String> {
    use mini_c_pp_engine::macros::MacroKind;
    let (mut session, _) = Session::for_test();
    session.opts = options_from_args(args)?;
    let mut pp = mini_c_pp_engine::Preprocessor::new(&mut session);
    pp.install_cli_defines();
    pp.install_predefined();
    pp.install_cli_undefines();
    let map = pp.session.source_map.read().map_err(|_| "internal source map lock poisoned")?;
    let mut lines = BTreeMap::new();
    for def in pp.macros.iter() {
        let name = pp.session.interner.get(def.name);
        let signature = match &def.kind {
            MacroKind::ObjectLike | MacroKind::Builtin(_) => name.to_owned(),
            MacroKind::FunctionLike { params, variadic, named_variadic } => {
                let mut parameters: Vec<String> = params.iter()
                    .map(|param| pp.session.interner.get(*param).to_owned()).collect();
                if *variadic {
                    parameters.push(match named_variadic {
                        Some(param) => format!("{}...", pp.session.interner.get(*param)),
                        None => "...".into(),
                    });
                }
                format!("{name}({})", parameters.join(","))
            }
        };
        let replacement = if matches!(&def.kind, MacroKind::Builtin(_)) {
            "<dynamic>".to_owned()
        } else {
            let mut replacement = String::new();
            for token in &def.body {
                if !replacement.is_empty() && token.leading_ws { replacement.push(' '); }
                let file = map.file(token.span.file);
                // Dump the logical (phase-2 spliced) spelling so the
                // inventory matches GCC -dM output (#10650).
                let raw = &file.src[token.span.lo.0 as usize..token.span.hi.0 as usize];
                replacement.push_str(&mini_c_pp_engine::lexer::strip_line_splices(raw));
            }
            replacement
        };
        lines.insert(name.to_owned(), format!("#define {signature} {replacement}\n"));
    }
    Ok(lines.into_values().collect::<Vec<_>>().concat())
}

pub fn file(path: &Path, args: &[std::ffi::OsString]) -> Result<String, String> {
    run_file(path, args, false, false).map(|(text, _, _)| text)
}

pub fn file_with_origins(path: &Path, args: &[std::ffi::OsString]) -> Result<(String, TokenOrigins), String> {
    run_file(path, args, true, false).map(|(text, origins, _)| (text, origins))
}

/// Collect active diagnostic pragmas with materialized-output offsets.
pub fn file_with_warning_policy(path: &Path, args: &[std::ffi::OsString])
    -> Result<(String, TokenOrigins, SourceWarningPolicy), String>
{
    run_file(path, args, true, true)
}

/// Translate preprocessing events without importing the preprocessor's own
/// warning registry into the semantic checker. Unknown frontend groups are
/// currently left to the preprocessor; conversion has one implemented child.
fn apply_diagnostic_event(policy: &mut SourceWarningPolicy, offset: usize, event: &DiagnosticPragmaEvent)
    -> Result<(), &'static str>
{
    let (name, setting) = match event {
        DiagnosticPragmaEvent::Push => return policy.push(offset),
        DiagnosticPragmaEvent::Pop => return policy.pop_or_reset(offset),
        DiagnosticPragmaEvent::Ignored(name) => (name, SourceWarningSetting::Ignored),
        DiagnosticPragmaEvent::Warning(name) => (name, SourceWarningSetting::Warning),
        DiagnosticPragmaEvent::Error(name) => (name, SourceWarningSetting::Error),
    };
    policy.set_option(offset, name, setting)
}

fn apply_pack_event(
    policy: &mut mini_c_syntax::pack::SourcePackPolicy, offset: usize, event: &PackPragmaEvent,
) -> Result<(), &'static str> {
    match *event {
        PackPragmaEvent::Push(value) => policy.push(offset, value.map(u64::from)),
        PackPragmaEvent::PushReset => {
            policy.push(offset, None)?;
            policy.set(offset, None)
        }
        PackPragmaEvent::Pop => policy.pop(offset),
        PackPragmaEvent::Set(value) => policy.set(offset, value.map(u64::from)),
    }
}

fn format_pack_event(event: &PackPragmaEvent) -> String {
    match *event {
        PackPragmaEvent::Push(Some(n)) => format!("#pragma pack(push, {n})\n"),
        PackPragmaEvent::Push(None) => "#pragma pack(push)\n".to_owned(),
        PackPragmaEvent::PushReset => "#pragma pack(push, 0)\n".to_owned(),
        PackPragmaEvent::Pop => "#pragma pack(pop)\n".to_owned(),
        PackPragmaEvent::Set(Some(n)) => format!("#pragma pack({n})\n"),
        PackPragmaEvent::Set(None) => "#pragma pack()\n".to_owned(),
    }
}

// The source map takes ownership of the decoded Arc. Scope the disk byte
// buffer here so it is freed *before* line indexing/expansion, rather
// than retaining a second whole-root allocation throughout compilation.
fn read_root_source(path: &Path) -> Result<Arc<str>, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("cannot read C source {}: {e}", path.display()))?;
    // Valid UTF-8 borrows the original bytes; legacy bytes are mapped to
    // private-use escape characters for reversible literal handling.
    Ok(Arc::from(mini_c_syntax::source_charset::decode_source_bytes(&bytes)))
}

/// Maximum number of skipped source lines materialized as blank output lines
/// before switching to a `# line "file"` marker, matching GCC `-E`.
const MAX_BLANK_LINES_WITHOUT_MARKER: u32 = 7;

/// Tracks the logical source location the materialized output maps to after
/// each emitted newline, so markers are only needed for actual file/line
/// discontinuities instead of every source line.
struct OutputLineState {
    mapped_file: Option<u32>,
    next_line: u32,
}

impl OutputLineState {
    fn new(root_file: u32) -> Self {
        Self { mapped_file: Some(root_file), next_line: 1 }
    }

    fn finish_line(&mut self, output: &mut String) {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
            if self.mapped_file.is_some() {
                self.next_line = self.next_line.saturating_add(1);
            }
        }
    }

    fn begin_file(
        &mut self,
        output: &mut String,
        file: u32,
        line: u32,
        marker_filename: impl FnOnce() -> String,
    ) {
        self.finish_line(output);
        output.push_str(&format!("# {} \"{}\"\n", line, marker_filename()));
        self.mapped_file = Some(file);
        self.next_line = line;
    }

    fn append_pack_line(&mut self, output: &mut String, line: &str) {
        self.finish_line(output);
        output.push_str(line);
        if self.mapped_file.is_some() {
            let newlines = line.bytes().filter(|b| *b == b'\n').count() as u32;
            self.next_line = self.next_line.saturating_add(newlines.max(1));
        }
    }

    fn align_token(
        &mut self,
        output: &mut String,
        logical_file: u32,
        logical_line: u32,
        marker_filename: impl FnOnce() -> String,
    ) {
        if !output.is_empty() && !output.ends_with('\n') {
            if self.mapped_file == Some(logical_file) && self.next_line == logical_line {
                return;
            }
            self.finish_line(output);
        }
        if self.mapped_file == Some(logical_file) {
            if logical_line == self.next_line {
                return;
            }
            if logical_line > self.next_line {
                let gap = logical_line - self.next_line;
                if gap <= MAX_BLANK_LINES_WITHOUT_MARKER {
                    for _ in 0..gap {
                        output.push('\n');
                    }
                    self.next_line = logical_line;
                    return;
                }
            }
        }
        output.push_str(&format!(
            "# {} \"{}\"\n",
            logical_line,
            marker_filename(),
        ));
        self.mapped_file = Some(logical_file);
        self.next_line = logical_line;
    }

    fn append_newline(&mut self, output: &mut String) {
        if !output.ends_with('\n') {
            output.push('\n');
            if self.mapped_file.is_some() {
                self.next_line = self.next_line.saturating_add(1);
            }
        }
    }
}

fn escape_marker_filename(name: &str) -> String {
    name.replace('\\', "\\\\").replace('"', "\\\"")
        .replace('\n', "\\n").replace('\r', "\\r")
}

fn run_file(path: &Path, args: &[std::ffi::OsString], track: bool, track_policy: bool)
    -> Result<(String, TokenOrigins, SourceWarningPolicy), String>
{
    let opts = options_from_args(args)?;
    let (mut session, captured) = Session::for_test();
    session.opts = opts;
    let source = read_root_source(path)?;
    let root = session.source_map.write()
        .map_err(|_| "internal source map lock poisoned")?
        .add_file(path.to_path_buf(), source);
    let root_filename = {
        let map = session.source_map.read().unwrap();
        escape_marker_filename(&map.file(root).name.to_string_lossy())
    };
    let mut preprocessor = mini_c_pp_engine::Preprocessor::new(&mut session);
    if track { preprocessor.enable_expansion_traces(); }
    if track_policy { preprocessor.enable_diagnostic_events(); }
    preprocessor.enable_pack_events();
    // Consume each expanded token chunk immediately, instead of retaining
    // a complete pp-token Vec while building a second full output String.
    // The callback receives current #line metadata from the preprocessor.
    // Nothing is committed: a late error discards all buffered text.
    let mut output = format!("# 1 \"{root_filename}\"\n");
    let mut origins = TokenOrigins::default();
    let mut warning_policy = SourceWarningPolicy::default();
    let mut names = std::collections::HashMap::<u32, Arc<str>>::new();
    let mut seen_physical_files = std::collections::HashSet::from([root.0]);
    let mut line_state = OutputLineState::new(root.0);
    let mut adapter_error: Option<String> = None;
    preprocessor.run_with_context_sink(root, &mut |context, chunk| {
        if adapter_error.is_some() {
            return;
        }
        let map = match context.session.source_map.read() {
            Ok(map) => map,
            Err(e) => {
                adapter_error = Some(format!("internal source map lock poisoned: {e}"));
                return;
            }
        };
        // Cache conversions only for this chunk, so raw Arc addresses cannot
        // be reused after the preprocessor releases its frames.
        let mut frame_cache = std::collections::HashMap::new();
        let mut events = context.diagnostic_events().iter().peekable();
        let mut pack_events = context.pack_events().iter().peekable();
        for (index, token) in chunk.into_iter().enumerate() {
            while events.peek().is_some_and(|(position, _)| *position == index) {
                let (_, event) = events.next().expect("peeked event");
                if let Err(error) = apply_diagnostic_event(&mut warning_policy, output.len(), event) {
                    adapter_error = Some(error.into());
                    return;
                }
            }
            while pack_events.peek().is_some_and(|(position, _)| *position == index) {
                let (_, event) = pack_events.next().expect("peeked pack event");
                line_state.append_pack_line(&mut output, &format_pack_event(event));
            }
            match token.kind {
                PpTokenKind::Whitespace | PpTokenKind::Eof => continue,
                PpTokenKind::Newline => {
                    line_state.append_newline(&mut output);
                    continue;
                }
                _ => {}
            }
            let source = map.file(token.span.file);
            let lo = token.span.lo.0 as usize;
            let hi = token.span.hi.0 as usize;
            let Some(raw) = source.source_slice(lo..hi) else {
                adapter_error = Some("preprocessor returned an invalid token span".into());
                return;
            };
            // C99 §5.1.1.2 phase 2 splices backslash-newline before
            // tokenization, and token spans keep physical byte ranges, so
            // the logical spelling recovered from a span must drop any
            // splice bytes it covers (#10650). Leading splices belong to
            // no logical character; map the logical token boundary to the
            // physical start/end used by diagnostics and line markers.
            let spelling = mini_c_pp_engine::lexer::strip_line_splices(raw);
            let (start_rel, end_rel) = crate::token_origins::logical_physical_bounds(raw, spelling.len());
            let logical_lo = lo + start_rel;
            let logical_hi = lo + end_rel;
            let (Ok(logical_lo32), Ok(logical_hi32)) =
                (u32::try_from(logical_lo), u32::try_from(logical_hi)) else {
                    adapter_error = Some("preprocessor token span exceeds source size".into());
                    return;
                };
            let mut logical_span = token.span;
            logical_span.lo.0 = logical_lo32;
            logical_span.hi.0 = logical_hi32;
            let original_file = !source.name.to_string_lossy().starts_with('<');
            if original_file {
                let physical_file = token.span.file.0;
                if physical_file != root.0 && !seen_physical_files.contains(&physical_file) {
                    seen_physical_files.insert(physical_file);
                    line_state.begin_file(&mut output, physical_file, 1, || {
                        escape_marker_filename(&source.name.to_string_lossy())
                    });
                } else {
                    seen_physical_files.insert(physical_file);
                }
                let logical_file = context.line_overrides.effective_file(
                    &map, token.span.file, logical_span.lo);
                let logical_line = context.line_overrides.effective_line(
                    &map, token.span.file, logical_span.lo);
                line_state.align_token(&mut output, logical_file.0, logical_line, || {
                    escape_marker_filename(&map.file(logical_file).name.to_string_lossy())
                });
            }
            // Token separation is conservative: 'a + + b' must not
            // become 'a ++ b', nor can adjacent pp-numbers merge.
            if !output.is_empty() && !output.ends_with('\n') {
                output.push(' ');
            }
            let expansion = if track {
                capture_expansion!(context, &map, index, frame_cache)
            } else { None };
            if track && (original_file || expansion.is_some()) {
                let logical_file = context.line_overrides.effective_file(
                    &map, token.span.file, logical_span.lo);
                let line = context.line_overrides.effective_line(
                    &map, token.span.file, logical_span.lo) as usize;
                let file = names.entry(logical_file.0).or_insert_with(||
                    Arc::from(map.file(logical_file).name.to_string_lossy().as_ref())).clone();
                origins.push(TokenOrigin {
                    output_start: output.len(), output_end: output.len() + spelling.len(),
                    source: source.src.clone(), source_start: logical_lo, source_end: logical_hi,
                    file, line,
                    column: map.lookup_line_col(token.span.file, logical_span.lo).col as usize,
                    expansion,
                });
            }
            output.push_str(&spelling);
        }
        for (_, event) in events {
            if let Err(error) = apply_diagnostic_event(&mut warning_policy, output.len(), event) {
                adapter_error = Some(error.into());
                return;
            }
        }
        for (_, event) in pack_events {
            line_state.append_pack_line(&mut output, &format_pack_event(event));
        }
    });

    // The preprocessing engine preserves the invocation site of
    // replacement-list tokens separately from their spelling spans, so
    // __LINE__ and __FILE__ inside nested macro calls use the caller.
    // Keep rcc's logical #line map alive while reconstructing the Mini-C
    // source stream. Physical token spans are not sufficient here: a source
    // file may have been renamed or renumbered by an active directive.
    let map = preprocessor.session.source_map.read()
        .map_err(|e| format!("internal source map lock poisoned: {e}"))?;
    let diagnostics = captured.diagnostics();
    let errors: Vec<_> = diagnostics.into_iter().filter(|d|
        matches!(d.level, Level::Error | Level::Bug)
    ).map(|d| {
        let location = d.labels.iter().find(|label| label.primary)
            .or_else(|| d.labels.first())
            .and_then(|label| {
                if label.span.file.0 == u32::MAX { return None; }
                let position = map.lookup_line_col(label.span.file, label.span.lo);
                let logical_file = preprocessor.line_overrides.effective_file(
                    &map, label.span.file, label.span.lo);
                let line = preprocessor.line_overrides.effective_line(
                    &map, label.span.file, label.span.lo);
                Some(format!("{}:{}:{}: ",
                    map.file(logical_file).name.display(), line, position.col))
            }).unwrap_or_default();
        match d.code {
            Some(code) => format!("{location}error[{code}]: {}", d.message),
            None => format!("{location}error: {}", d.message),
        }
    }).collect();
    if !errors.is_empty() { return Err(errors.join("\n")); }

    if let Some(error) = adapter_error {
        return Err(error);
    }
    if !output.ends_with('\n') {
        output.push('\n');
    }
    Ok((output, origins, warning_policy))
}

fn c_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|ch| matches!(ch, '_' | '$') || ch.is_ascii_alphabetic()) &&
        chars.all(|ch| matches!(ch, '_' | '$') || ch.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsString, time::{SystemTime, UNIX_EPOCH}};

    #[test]
    fn named_variadic_dialect_policy_is_explicit() {
        let enabled = |args: &[&str]| {
            options_from_args(&args.iter().map(OsString::from).collect::<Vec<_>>())
                .unwrap().gnu_named_variadic
        };
        assert!(!enabled(&[]));
        assert!(enabled(&["-std=gnu99"]));
        assert!(enabled(&["-D_GNU_SOURCE"]));
        assert!(!enabled(&["-D_GNU_SOURCE", "-U_GNU_SOURCE"]));
        assert!(!enabled(&["-std=c99", "-D_GNU_SOURCE"]));
        assert!(!enabled(&["-std=gnu99", "-std=c99"]));
    }

    fn normalized_materialized_signature(text: &str) -> Vec<String> {
        let mut lines = Vec::new();
        for line in text.lines() {
            if line.trim().is_empty() {
                lines.push(String::new());
                continue;
            }
            if let Some((line_no, file)) = crate::source_map::parse_marker(line) {
                let file = file.unwrap_or_default();
                if line_no == 0 || matches!(file.as_str(), "<built-in>" | "<command-line>") {
                    continue;
                }
                lines.push(format!("# {line_no} \"{file}\""));
            } else {
                lines.push(line.chars().filter(|ch| !ch.is_whitespace()).collect());
            }
        }
        lines
    }

    fn filename_marker_count(text: &str) -> usize {
        text.lines().filter(|line| {
            matches!(
                crate::source_map::parse_marker(line),
                Some((line_no, Some(file)))
                    if line_no > 0 && !matches!(file.as_str(), "<built-in>" | "<command-line>")
            )
        }).count()
    }

    #[test]
    fn materialized_markers_only_at_discontinuities_and_preserve_mapping() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-marker-density-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("many.c");
        let lines = 200usize;
        let mut source = String::new();
        for i in 0..lines {
            source.push_str(&format!("int item_{i};\n"));
        }
        std::fs::write(&root, &source).unwrap();
        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        let output = file(&root, &args).expect("materialized internal CPP output");
        let root_text = root.to_string_lossy().to_string();
        assert_eq!(filename_marker_count(&output), 1, "{output}");
        assert_eq!(
            output.matches(&root_text).count(),
            1,
            "filename must not repeat for synchronized lines: {output}"
        );
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, root.to_str().unwrap(),
        );
        for i in 0..lines {
            let needle = format!("item_{i}");
            let offset = output.find(&needle).expect("declaration in output");
            let origin = map.origin(offset);
            assert!(origin.file.ends_with("many.c"), "{origin:?}");
            assert_eq!(origin.line, i + 1, "{needle}");
        }

        let blanks = dir.join("blanks.c");
        std::fs::write(&blanks, "int a;\n\nint b;\n\n\nint c;\n").unwrap();
        let output = file(&blanks, &args).expect("blank-line output");
        assert_eq!(filename_marker_count(&output), 1, "{output}");
        assert_eq!(output.lines().filter(|line| line.is_empty()).count(), 3, "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, blanks.to_str().unwrap(),
        );
        for (needle, line) in [("int a", 1), ("int b", 3), ("int c", 6)] {
            assert_eq!(map.origin(output.find(needle).unwrap()).line, line, "{needle}");
        }

        let gap = dir.join("gap.c");
        std::fs::write(&gap, format!("int a;\n{}int b;\n", "\n".repeat(20))).unwrap();
        let output = file(&gap, &args).expect("large-gap output");
        assert_eq!(filename_marker_count(&output), 2, "{output}");
        assert!(output.contains("# 22 \""), "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, gap.to_str().unwrap(),
        );
        assert_eq!(map.origin(output.find("int b").unwrap()).line, 22);

        let header = dir.join("h.h");
        std::fs::write(&header, "#ifndef H_H\n#define H_H\nint from_header;\n#endif\n").unwrap();
        let included = dir.join("inc.c");
        std::fs::write(&included, "#include \"h.h\"\nint after;\n").unwrap();
        let output = file(&included, &args).expect("include output");
        assert_eq!(filename_marker_count(&output), 3, "{output}");
        assert!(output.contains(&format!("# 1 \"{}\"", header.display())), "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, included.to_str().unwrap(),
        );
        let header_origin = map.origin(output.find("from_header").unwrap());
        assert!(header_origin.file.ends_with("h.h"), "{header_origin:?}");
        assert_eq!(header_origin.line, 3);
        let after_origin = map.origin(output.find("int after").unwrap());
        assert!(after_origin.file.ends_with("inc.c"), "{after_origin:?}");
        assert_eq!(after_origin.line, 2);

        let line = dir.join("line.c");
        std::fs::write(
            &line,
            "int a;\n#line 100 \"virtual.c\"\nint b;\nint c;\n#line 5\nint d;\n",
        ).unwrap();
        let output = file(&line, &args).expect("line output");
        assert_eq!(filename_marker_count(&output), 3, "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, line.to_str().unwrap(),
        );
        for (needle, file, line_no) in [
            ("int a", line.to_string_lossy().to_string(), 1),
            ("int b", "virtual.c".to_string(), 100),
            ("int c", "virtual.c".to_string(), 101),
            ("int d", "virtual.c".to_string(), 5),
        ] {
            let origin = map.origin(output.find(needle).unwrap());
            assert_eq!(origin.file, file, "{needle}");
            assert_eq!(origin.line, line_no, "{needle}");
        }

        let pack = dir.join("pack.c");
        std::fs::write(
            &pack,
            "int a;\n#pragma pack(push, 1)\nint b;\n#pragma pack(pop)\nint c;\n",
        ).unwrap();
        let output = file(&pack, &args).expect("pack output");
        assert_eq!(filename_marker_count(&output), 1, "{output}");
        assert!(output.contains("#pragma pack(push, 1)"), "{output}");
        assert!(output.contains("#pragma pack(pop)"), "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, pack.to_str().unwrap(),
        );
        for (needle, line_no) in [("int a", 1), ("int b", 3), ("int c", 5)] {
            assert_eq!(map.origin(output.find(needle).unwrap()).line, line_no, "{needle}");
        }

        let macro_file = dir.join("macro.c");
        std::fs::write(
            &macro_file,
            "#define VAL 42\nint a;\nint b = VAL;\n",
        ).unwrap();
        let output = file(&macro_file, &args).expect("macro-origin output");
        assert_eq!(filename_marker_count(&output), 2, "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, macro_file.to_str().unwrap(),
        );
        // Match the token line, not a coincidental "42" in a filename marker.
        let macro_offset = output.find("\n42\n").expect("macro replacement token line") + 1;
        assert_eq!(map.origin(macro_offset).line, 1, "{output}");
        let semi = macro_offset + output[macro_offset..].find(';').expect("macro semicolon");
        assert_eq!(map.origin(semi).line, 3, "{output}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unterminated_comment_lexical_error_matches_cc_in_batch_and_stream() {
        use crate::{Config, Error};

        let dir = std::env::temp_dir().join(format!(
            "mini-c-comment-eof-{}-{}",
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
        let large_unterminated = dir.join("large_unterminated.c");
        std::fs::write(
            &large_unterminated,
            format!("int valid; /*{}", "x\n".repeat(80_000)),
        ).unwrap();

        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        let host_cc = Config {
            executable: OsString::from("cc"),
            args: vec![
                OsString::from("-E"),
                OsString::from("-std=c11"),
                OsString::from("-pedantic-errors"),
                OsString::from("-nostdinc"),
            ],
        };
        for (path, expected_file, column) in [
            (&root_unterminated, &root_unterminated, 12),
            (&root_newline, &root_newline, 12),
            (&nested_unterminated, &nested_unterminated, 12),
            (&include, &header, 19),
            (&large_unterminated, &large_unterminated, 12),
        ] {
            let location = format!("{}:1:{column}:", expected_file.display());
            let batch = file(path, &args).expect_err("batch must reject unterminated comment");
            assert!(batch.contains(&location), "{batch}");
            assert!(batch.contains("error[E0004]"), "{batch}");
            assert!(batch.contains("unterminated block comment"), "{batch}");
            assert_eq!(
                batch.matches("unterminated block comment").count(),
                1,
                "duplicate lexical diagnostic: {batch}"
            );
            let stream_error = stream::start(path, &args)
                .expect("start streaming internal CPP")
                .collect::<Result<Vec<_>, _>>()
                .expect_err("stream must reject unterminated comment");
            assert!(stream_error.contains(&location), "{stream_error}");
            assert!(stream_error.contains("error[E0004]"), "{stream_error}");
            assert_eq!(
                stream_error.matches("unterminated block comment").count(),
                1,
                "duplicate streamed lexical diagnostic: {stream_error}"
            );
            match crate::file(path, &host_cc) {
                Err(Error::Failed { stderr, .. }) => {
                    assert!(stderr.contains("unterminated comment"), "GCC: {stderr}");
                }
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!(
                    "unexpected host cc failure for {}: {error}",
                    path.display()
                ),
                Ok(output) => panic!(
                    "host cc accepted unterminated comment in {}: {output}",
                    path.display()
                ),
            }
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
            let batch = file(&path, &args)
                .unwrap_or_else(|error| panic!("{name} batch rejected valid comment: {error}"));
            assert!(batch.contains("int valid"), "{name}: {batch}");
            let streamed = stream::start(&path, &args)
                .expect("start streaming valid comment")
                .map(|token| token.expect("stream token").spelling.to_string())
                .collect::<Vec<_>>();
            assert_eq!(streamed, ["int", "valid", ";"], "{name}");
            match crate::file(&path, &host_cc) {
                Ok(output) => assert!(output.contains("int valid"), "{name}: {output}"),
                Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("{name}: host cc rejected valid comment: {error}"),
            }
        }

        let large_closed = dir.join("large_closed.c");
        let mut large_source = String::from("int before; /*");
        large_source.push_str(&"x\n".repeat(80_000));
        large_source.push_str("*/\nint after;\n");
        std::fs::write(&large_closed, large_source).unwrap();
        let batch = file(&large_closed, &args).expect("large closed comment batch");
        assert!(batch.contains("int before") && batch.contains("int after"), "{batch}");
        let streamed = stream::start(&large_closed, &args)
            .expect("start large closed comment stream")
            .map(|token| token.expect("stream token").spelling.to_string())
            .collect::<Vec<_>>();
        assert!(
            streamed.iter().any(|token| token == "before")
                && streamed.iter().any(|token| token == "after"),
            "{streamed:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn include_next_search_origin_matches_cc_in_batch_and_stream() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-include-next-origin-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        let c = dir.join("c");
        let src = dir.join("src");
        let src2 = dir.join("src2");
        for path in [a.join("sub").join("deep"), b.clone(), c.clone(), src.join("sub"), src2.clone()] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            a.join("sub").join("wrapper.h"),
            "#ifndef WRAPPER_H\n#define WRAPPER_H\n#include_next <target.h>\nint from_wrapper;\n#endif\n",
        ).unwrap();
        std::fs::write(
            a.join("target.h"),
            "#ifndef TARGET_H\n#define TARGET_H\nint wrong_root;\n#endif\n",
        ).unwrap();
        std::fs::write(
            b.join("target.h"),
            "#ifndef TARGET_H\n#define TARGET_H\nint correct_next_root;\n#endif\n",
        ).unwrap();
        let subdir_root = src.join("subdir.c");
        std::fs::write(&subdir_root, "#include <sub/wrapper.h>\n#include <sub/wrapper.h>\n").unwrap();

        std::fs::write(
            a.join("sub").join("deep").join("chain_wrap.h"),
            "#include_next <chain_mid.h>\nint from_chain_wrap;\n",
        ).unwrap();
        std::fs::write(a.join("chain_mid.h"), "int wrong_a_mid;\n").unwrap();
        std::fs::write(
            b.join("chain_mid.h"),
            "#include_next <chain_target.h>\nint from_chain_mid;\n",
        ).unwrap();
        std::fs::write(b.join("chain_target.h"), "int wrong_b_target;\n").unwrap();
        std::fs::write(c.join("chain_target.h"), "int correct_c_target;\n").unwrap();
        let chain_root = src.join("chain.c");
        std::fs::write(&chain_root, "#include <sub/deep/chain_wrap.h>\n").unwrap();

        std::fs::write(
            src.join("sub").join("quoted_wrap.h"),
            "#include_next \"quoted_target.h\"\nint from_quoted_wrap;\n",
        ).unwrap();
        std::fs::write(src.join("sub").join("quoted_target.h"), "int local_sub_target;\n").unwrap();
        std::fs::write(a.join("quoted_target.h"), "int first_quoted_target;\n").unwrap();
        std::fs::write(b.join("quoted_target.h"), "int second_quoted_target;\n").unwrap();
        let quoted_root = src.join("quoted.c");
        std::fs::write(&quoted_root, "#include \"sub/quoted_wrap.h\"\n").unwrap();

        std::fs::write(
            a.join("sub").join("quoted_search_wrap.h"),
            "#include_next <quoted_search_target.h>\nint from_search_quoted;\n",
        ).unwrap();
        std::fs::write(a.join("quoted_search_target.h"), "int wrong_search_target;\n").unwrap();
        std::fs::write(b.join("quoted_search_target.h"), "int correct_search_target;\n").unwrap();
        let quoted_search_root = src2.join("quoted_search.c");
        std::fs::write(&quoted_search_root, "#include \"sub/quoted_search_wrap.h\"\n").unwrap();

        std::fs::write(
            a.join("sub").join("probe_wrap.h"),
            concat!(
                "#if __has_include_next(<target.h>)\nprobe_target_yes\n#else\nprobe_target_no\n#endif\n",
                "#if __has_include_next(<probe_only_a.h>)\nprobe_onlya_yes\n#else\nprobe_onlya_no\n#endif\n",
                "int from_probe_wrap;\n",
            ),
        ).unwrap();
        std::fs::write(a.join("probe_only_a.h"), "int only_a;\n").unwrap();
        let probe_root = src.join("probe.c");
        std::fs::write(&probe_root, "#include <sub/probe_wrap.h>\n").unwrap();

        struct Case {
            name: &'static str,
            root: PathBuf,
            include_dirs: Vec<PathBuf>,
            expected: Vec<&'static str>,
            forbidden: Vec<&'static str>,
        }
        let cases = vec![
            Case { name: "subdir", root: subdir_root, include_dirs: vec![a.clone(), b.clone()],
                expected: vec!["correct_next_root", "from_wrapper"], forbidden: vec!["wrong_root"] },
            Case { name: "chain", root: chain_root, include_dirs: vec![a.clone(), b.clone(), c.clone()],
                expected: vec!["from_chain_wrap", "from_chain_mid", "correct_c_target"],
                forbidden: vec!["wrong_a_mid", "wrong_b_target"] },
            Case { name: "quoted", root: quoted_root, include_dirs: vec![a.clone(), b.clone()],
                expected: vec!["from_quoted_wrap", "first_quoted_target"],
                forbidden: vec!["local_sub_target", "second_quoted_target"] },
            Case { name: "quoted_search", root: quoted_search_root, include_dirs: vec![a.clone(), b.clone()],
                expected: vec!["from_search_quoted", "correct_search_target"],
                forbidden: vec!["wrong_search_target"] },
            Case { name: "probe", root: probe_root, include_dirs: vec![a.clone(), b.clone()],
                expected: vec!["probe_target_yes", "probe_onlya_no", "from_probe_wrap"],
                forbidden: vec!["probe_target_no", "probe_onlya_yes"] },
        ];
        for Case { name, root, include_dirs, expected, forbidden } in cases {
            let mut args = vec![OsString::from("-E"), OsString::from("-nostdinc")];
            for include_dir in &include_dirs {
                args.push(OsString::from(format!("-I{}", include_dir.display())));
            }
            let batch = file(&root, &args)
                .unwrap_or_else(|error| panic!("{name}: internal batch failed: {error}"));
            for needle in &expected {
                assert!(batch.contains(needle), "{name}: missing {needle}: {batch}");
            }
            for needle in &forbidden {
                assert!(!batch.contains(needle), "{name}: leaked {needle}: {batch}");
            }
            let streamed = stream::start(&root, &args)
                .expect("start include_next stream")
                .map(|token| token.expect("stream token").spelling.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            for needle in &expected {
                assert!(streamed.contains(needle), "{name}: stream missing {needle}: {streamed}");
            }
            for needle in &forbidden {
                assert!(!streamed.contains(needle), "{name}: stream leaked {needle}: {streamed}");
            }
            let external = crate::file(&root, &crate::Config {
                executable: OsString::from("cc"),
                args: args.clone(),
            });
            match external {
                Ok(output) => {
                    let tokens = |text: &str| {
                        mini_c_syntax::lexer::scan(text)
                            .unwrap_or_else(|error| panic!("{name}: scan failed: {error:?}"))
                            .into_iter()
                            .map(|token| token.text.to_string())
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        tokens(&batch),
                        tokens(&output),
                        "{name}: internal:\n{batch}\nGCC:\n{output}",
                    );
                }
                Err(crate::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("{name}: host cc failed: {error}"),
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn materialized_marker_and_blank_line_structure_matches_cc() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-marker-oracle-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut consecutive = String::new();
        for i in 0..64 { consecutive.push_str(&format!("int v{i};\n")); }
        let mut gaps = String::new();
        for i in 0..=12 {
            for _ in 0..i { gaps.push('\n'); }
            gaps.push_str(&format!("int g{i};\n"));
        }
        let fixtures: Vec<(&str, String)> = vec![
            ("consecutive.c", consecutive),
            ("gaps.c", gaps),
            ("conditions.c", "int a;\n#if 0\nint skip;\n#endif\nint b;\n#if defined(NOPE)\nint x;\n#else\nint c;\n#endif\n".into()),
            ("leading.c", "\n\n\nint lead;\n".into()),
            ("directives.c", "#define A 1\n#define B 2\n".into()),
            ("empty.c", String::new()),
            ("line.c", "int a;\n#line 100 \"virtual.c\"\nint b;\nint c;\n#line 5\nint d;\n".into()),
            ("linefirst.c", "#line 45 \"generated.c\"\nint first;\nint second;\n".into()),
            ("pack.c", "int a;\n#pragma pack(push, 1)\nint b;\n#pragma pack(pop)\nint c;\n".into()),
            ("macro.c", "#define ID(x) x\nint a =\nID(1);\nint b = ID(2);\n".into()),
            ("include.c", "#include \"oracle_hdr.h\"\nint after;\n".into()),
            ("header_gap.c", "#include \"oracle_gap.h\"\nint after;\n".into()),
        ];
        std::fs::write(
            dir.join("oracle_hdr.h"),
            "#ifndef ORACLE_HDR_H\n#define ORACLE_HDR_H\nint from_header;\n#endif\n",
        ).unwrap();
        std::fs::write(dir.join("oracle_gap.h"), format!("{}int from_gap;\n", "\n".repeat(9))).unwrap();
        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        for (name, source) in fixtures {
            let root = dir.join(name);
            std::fs::write(&root, source).unwrap();
            let internal = file(&root, &args).expect("internal materialized output");
            let external = crate::file(&root, &crate::Config {
                executable: OsString::from("cc"),
                args: args.to_vec(),
            });
            let external = match external {
                Ok(output) => output,
                Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => panic!("host cc failed for {name}: {error}"),
            };
            assert_eq!(
                normalized_materialized_signature(&internal),
                normalized_materialized_signature(&external),
                "{name}: internal:\n{internal}\nGCC:\n{external}"
            );
            assert_eq!(
                filename_marker_count(&internal),
                filename_marker_count(&external),
                "{name}: marker count mismatch\ninternal:\n{internal}\nGCC:\n{external}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rv64_cpp_isa_predefines_match_selected_profile() {
        let dir = std::env::temp_dir().join(format!("mini-c-rv64-cpp-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("target.c");
        std::fs::write(&root, r#"
#if !defined(__riscv) || __riscv_xlen != 64 || !defined(__LP64__) || __STDC_HOSTED__ != 0
#error wrong RV64 data model
#endif
#if defined(__x86_64__) || defined(__amd64__) || defined(__aarch64__) || defined(__linux__)
#error host macros leaked
#endif
#if !defined(__riscv_float_abi_soft)
#error wrong ABI for current RV64 integer ISA
#endif
int result = __SIZEOF_POINTER__;
#ifdef __riscv_mul
int mul;
#endif
#ifdef __riscv_div
int div;
#endif
#ifdef __riscv_zba
int zba;
#endif
"#).unwrap();
        for (isa, mul, div) in [("rv64i", false, false), ("rv64izmmul", true, false), ("rv64im", true, true), ("rv64izba", false, false)] {
            let args = [OsString::from(format!("--cpp-target={isa}"))];
            let opts = options_from_args(&args).unwrap();
            assert!(opts.system_include_paths.is_empty());
            let tokens = stream::start(&root, &args).unwrap()
                .map(|token| token.map(|t| t.spelling.to_string()))
                .collect::<Result<Vec<_>, _>>().unwrap();
            assert_eq!(&tokens[..5], ["int", "result", "=", "8", ";"]);
            assert_eq!(tokens.iter().any(|t| t == "mul"), mul);
            assert_eq!(tokens.iter().any(|t| t == "div"), div);
            assert_eq!(tokens.iter().any(|t| t == "zba"), isa == "rv64izba");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_cpp_targets_select_architecture_and_lp64_layout() {
        for (name, arch, expected, absent) in [
            ("x86_64", Arch::X86_64, "__x86_64__", "__aarch64__"),
            ("aarch64", Arch::Aarch64, "__aarch64__", "__x86_64__"),
        ] {
            let args = [OsString::from("-nostdinc"), OsString::from(format!("--cpp-target={name}"))];
            let opts = options_from_args(&args).unwrap();
            assert_eq!(opts.target.arch, arch);
            assert_eq!(opts.target.pointer_width, 64);
            assert_eq!(opts.target.layouts.long.size, 8);
            let dir = std::env::temp_dir().join(format!("mini-c-target-{name}-{}-{}", std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
            std::fs::create_dir_all(&dir).unwrap();
            let root = dir.join("target.c");
            std::fs::write(&root, format!("#if !defined({expected}) || defined({absent}) || !defined(__LP64__)\n#error wrong target\n#endif\nint answer = __SIZEOF_POINTER__;\n")).unwrap();
            let result = stream::start(&root, &args).unwrap()
                .map(|token| token.map(|t| t.spelling.to_string()))
                .collect::<Result<Vec<_>, _>>();
            std::fs::remove_dir_all(dir).unwrap();
            assert_eq!(result.unwrap(), ["int", "answer", "=", "8", ";"]);
        }
    }

    #[test]
    fn wasm32_cpp_target_uses_real_ilp32_builtin_layout_and_no_host_arch() {
        let opts=options_from_args(&[
            OsString::from("-E"),OsString::from("-nostdinc"),
            OsString::from("--cpp-target=wasm32"),
            OsString::from("-D__wasm32__=1"),
        ]).unwrap();
        assert_eq!(opts.target.pointer_width,32);
        assert_eq!(opts.target.layouts.long.size,4);
        assert_eq!(opts.target.layouts.pointer.size,4);
        assert_eq!(opts.target.os,mini_c_pp_engine::session::Os::None);

        let dir=std::env::temp_dir().join(format!(
            "mini-c-wasm32-internal-cpp-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root=dir.join("main.c");
        std::fs::write(&root,r#"
            #if !defined(__wasm32__) || !defined(__ILP32__)
            #error wasm_target_missing
            #endif
            #if __SIZEOF_POINTER__ != 4 || __SIZEOF_LONG__ != 4
            #error wrong_wasm32_ilp32_builtin
            #endif
            #if __STDC_HOSTED__ != 0 || defined(__LP64__)
            #error host_data_model_leaked
            #endif
            #if defined(__i386__) || defined(__x86_64__) || defined(__linux__)
            #error host_architecture_leaked
            #endif
            int result = __SIZEOF_POINTER__+__SIZEOF_LONG__;
        "#).unwrap();
        let result=file(&root,&[
            OsString::from("-E"),OsString::from("-nostdinc"),
            OsString::from("--cpp-target=wasm32"),
            OsString::from("-D__wasm32__=1"),
            OsString::from("-D__ILP32__=1"),
        ]);
        let _=std::fs::remove_dir_all(dir);
        let output=result.expect("wasm32 internal C preprocessing");
        assert!(output.contains("result = 4 + 4") ||
            output.contains("result = 4+4"),"{output}");
    }

    #[test]
    fn internal_cpp_many_conditions_keep_branches_and_origins() {
        const CONDITIONS: usize = 512;
        let dir = std::env::temp_dir().join(format!(
            "mini-c-internal-conditions-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("conditions.c");
        let mut source = String::from("#define PRESENT 1\n");
        for i in 0..CONDITIONS {
            match i % 4 {
                0 => source.push_str(&format!(
                    "#if defined(PRESENT)\nint c{i};\n#else\n#error present macro was missed\n#endif\n"
                )),
                1 => source.push_str(&format!(
                    "#if defined(MISSING)\n#error missing macro was reported defined\n#else\nint c{i};\n#endif\n"
                )),
                2 => source.push_str(&format!(
                    "#if MISSING\n#error undefined identifier was nonzero\n#else\nint c{i};\n#endif\n"
                )),
                _ => source.push_str(&format!(
                    "#if __has_include(<stddef.h>)\nint c{i};\n#else\n#error compiler stddef was not found\n#endif\n"
                )),
            }
        }
        source.push_str("int sentinel = 7;\n");
        let sentinel_line = source.lines().count();
        std::fs::write(&root, source).unwrap();
        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        let batch = file_with_origins(&root, &args);
        let streamed = stream::start(&root, &args)
            .expect("start streaming internal CPP")
            .collect::<Result<Vec<_>, _>>();
        std::fs::remove_dir_all(dir).unwrap();

        let (output, origins) = batch.expect("batch internal CPP");
        assert_eq!(
            output.matches("int c").count(),
            CONDITIONS,
            "all active branches must survive batch preprocessing"
        );
        let sentinel_offset = output.find("sentinel").expect("sentinel token");
        let origin = origins.lookup(sentinel_offset).expect("sentinel origin");
        assert_eq!(origin.line, sentinel_line, "batch logical line mapping");
        assert_eq!(origin.file.as_ref(), root.to_str().unwrap());

        let streamed = streamed.expect("streaming internal CPP");
        let markers = streamed
            .iter()
            .filter(|token| {
                token.spelling.strip_prefix('c').is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                })
            })
            .count();
        assert_eq!(markers, CONDITIONS, "all active branches must survive streaming preprocessing");
        let sentinel = streamed
            .iter()
            .find(|token| token.spelling.as_ref() == "sentinel")
            .expect("streaming sentinel token");
        assert_eq!(sentinel.line as usize, sentinel_line, "streaming logical line mapping");
        assert_eq!(sentinel.file.as_ref(), root.to_str().unwrap());
    }

    #[test]
    fn internal_adapter_consumes_many_macro_free_chunks_in_order() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-stream-adapter-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("many.c");
        let mut source = String::new();
        for i in 0..2_000 {
            source.push_str(&format!("int item_{i} = {i};\\n"));
        }
        std::fs::write(&root, source.replace("\\n", "\n")).unwrap();
        let result = file(&root, &[OsString::from("-E"), OsString::from("-nostdinc")]);
        std::fs::remove_dir_all(dir).unwrap();
        let output = result.expect("internal streaming output must be accepted");
        assert!(output.contains("item_0 = 0"), "first declaration missing");
        assert!(output.contains("item_1999 = 1999"), "last declaration missing");
        assert_eq!(output.matches("int item_").count(), 2_000);
    }

    #[test]
    fn default_hosted_options_defer_system_include_discovery() {
        let hosted = options_from_args(&[OsString::from("-E")]).unwrap();
        assert!(hosted.auto_system_include_paths);
        assert!(hosted.system_include_paths.is_empty());

        let explicit = options_from_args(&[
            OsString::from("-E"),
            OsString::from("-isystem/project/system"),
            OsString::from("--sysroot=/sdk"),
        ]).unwrap();
        assert!(explicit.auto_system_include_paths);
        assert_eq!(explicit.system_include_paths, vec![PathBuf::from("/project/system")]);
        assert_eq!(explicit.sysroot, Some(PathBuf::from("/sdk")));

        let nostdinc = options_from_args(&[
            OsString::from("-E"), OsString::from("-nostdinc"),
        ]).unwrap();
        assert!(!nostdinc.auto_system_include_paths);
        assert!(nostdinc.system_include_paths.is_empty());
    }

    #[test]
    fn predefined_dump_does_not_depend_on_implicit_include_discovery() {
        let hosted = predefined_macro_dump(&[OsString::from("--cpp-target=x86_64")]).unwrap();
        let no_stdinc = predefined_macro_dump(&[
            OsString::from("--cpp-target=x86_64"),
            OsString::from("-nostdinc"),
        ]).unwrap();
        assert_eq!(hosted, no_stdinc);
    }

    #[test]
    fn separated_gcc_cpp_options_match_attached_forms_in_both_adapters() {
        let split = [
            OsString::from("-E"), OsString::from("-nostdinc"),
            OsString::from("-I"), OsString::from("/project/includes"),
            OsString::from("-isystem"), OsString::from("/sdk/includes"),
            OsString::from("--sysroot"), OsString::from("/sdk"),
            OsString::from("-D"), OsString::from("ANSWER=41"),
            OsString::from("-U"), OsString::from("ANSWER"),
            OsString::from("-D"), OsString::from("ANSWER=42"),
        ];
        let attached = [
            OsString::from("-E"), OsString::from("-nostdinc"),
            OsString::from("-I/project/includes"),
            OsString::from("-isystem/sdk/includes"),
            OsString::from("--sysroot=/sdk"),
            OsString::from("-DANSWER=41"),
            OsString::from("-UANSWER"),
            OsString::from("-DANSWER=42"),
        ];
        let split = options_from_args(&split).unwrap();
        let attached = options_from_args(&attached).unwrap();
        assert_eq!(split.include_paths, attached.include_paths);
        assert_eq!(split.system_include_paths, attached.system_include_paths);
        assert_eq!(split.sysroot, attached.sysroot);
        assert_eq!(split.cli_defines, attached.cli_defines);
        assert_eq!(split.cli_undefines, attached.cli_undefines);
        assert_eq!(split.cli_defines, vec![("ANSWER".into(), Some("42".into()))]);
    }


    #[test]
    fn separated_flags_work_in_batch_and_streaming_cpp() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-cpp-split-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("source.c");
        std::fs::write(dir.join("constants.h"), "#define BASE 9\n").unwrap();
        std::fs::write(&root, "#include \"constants.h\"\nint answer = BASE + OFFSET;\n").unwrap();
        let args = vec![
            OsString::from("-E"), OsString::from("-nostdinc"),
            OsString::from("-I"), dir.clone().into_os_string(),
            OsString::from("-D"), OsString::from("OFFSET=33"),
        ];
        let batch = file(&root, &args).expect("split flags in batch preprocessor");
        let stream = stream::start(&root, &args)
            .expect("split flags in streaming preprocessor")
            .map(|token| token.expect("stream token").spelling.to_string())
            .collect::<Vec<_>>().join(" ");
        std::fs::remove_dir_all(dir).unwrap();
        for output in [batch.as_str(), stream.as_str()] {
            assert!(output.contains("answer"), "{output}");
            assert!(output.contains("9"), "{output}");
            assert!(output.contains("33"), "{output}");
        }
    }

    #[test]
    fn separated_gcc_cpp_options_reject_missing_and_flag_operands() {
        for args in [
            vec!["-I"], vec!["-D"], vec!["-U"],
            vec!["-isystem"], vec!["--sysroot"],
            vec!["-I", "-DNAME=1"], vec!["-D", "-UFOO"],
            vec!["-isystem", "-nostdinc"],
            vec!["--sysroot", "-E"],
        ] {
            let options = args.iter().copied().map(OsString::from).collect::<Vec<_>>();
            let error = options_from_args(&options).unwrap_err();
            assert!(error.contains("requires"), "{args:?}: {error}");
        }
    }

    #[test]
    fn cli_macro_names_and_unsupported_options_are_checked() {
        assert!(c_identifier("HELLO_123"));
        assert!(!c_identifier("123HELLO"));
        assert!(!c_identifier("bad-name"));
        assert!(!c_identifier(""));
        let args = [OsString::from("-E"), OsString::from("-include"),
            OsString::from("header.h")];
        assert!(file(Path::new("/unused/source.c"), &args).unwrap_err()
            .contains("unsupported internal preprocessor option"));
    }

    #[test]
    fn explicit_sysroot_headers_resolve_from_lazy_system_roots() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-sysroot-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let include = dir.join("usr").join("include");
        std::fs::create_dir_all(&include).unwrap();
        std::fs::write(include.join("sysroot_header.h"), "#define SYSROOT_VALUE 71\n").unwrap();
        let root = dir.join("root.c");
        std::fs::write(&root,
            "#include <sysroot_header.h>\nint value = SYSROOT_VALUE;\n"
        ).unwrap();
        let args = [
            OsString::from("-E"),
            OsString::from(format!("--sysroot={}", dir.display())),
        ];
        let opts = options_from_args(&args).unwrap();
        assert!(opts.auto_system_include_paths);
        assert!(opts.system_include_paths.is_empty());
        let result = file(&root, &args);
        let _ = std::fs::remove_dir_all(dir);
        let output = result.unwrap();
        assert!(output.contains("SYSROOT_VALUE") || output.contains("71"), "{output}");
    }

    #[test]
    fn isystem_include_directory_is_used_after_project_include_paths() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-isystem-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let user = dir.join("user");
        let system = dir.join("system");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(user.join("values.h"), "int user_header;\n").unwrap();
        std::fs::write(system.join("values.h"), "int system_header;\n").unwrap();
        std::fs::write(system.join("system_only.h"), "#define FROM_SYSTEM 42\n").unwrap();
        let root = dir.join("root.c");
        std::fs::write(&root,
            "#include <values.h>\n#include <system_only.h>\nint value = FROM_SYSTEM;\n"
        ).unwrap();
        let result = file(&root, &[
            OsString::from("-E"),
            OsString::from(format!("-I{}", user.display())),
            OsString::from(format!("-isystem{}", system.display())),
            OsString::from("-nostdinc"),
        ]);
        let _ = std::fs::remove_dir_all(dir);
        let output = result.unwrap();
        assert!(output.contains("user_header"), "{output}");
        assert!(!output.contains("system_header"), "{output}");
        assert!(output.contains("42"), "{output}");
    }

    #[test]
    fn command_line_gnu_source_can_be_redefined_by_real_sources() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-gnu-feature-redefine-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("unit.c");
        std::fs::write(&root,
            "#define _GNU_SOURCE\n#ifdef _GNU_SOURCE\nint selected = 1;\n#endif\n"
        ).unwrap();
        let output = file(&root, &[
            OsString::from("-E"), OsString::from("-D_GNU_SOURCE")
        ]);
        std::fs::remove_dir_all(dir).unwrap();
        let output = output.unwrap();
        assert!(output.contains("selected"), "{output}");
    }

    #[test]
    fn arbitrary_cli_macro_redefinition_still_fails_under_strict_c99() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-strict-redefine-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("unit.c");
        std::fs::write(&root, "#define USER_VALUE 2\nint selected = USER_VALUE;\n").unwrap();
        let result = file(&root, &[
            OsString::from("-E"), OsString::from("-DUSER_VALUE=1")
        ]);
        std::fs::remove_dir_all(dir).unwrap();
        let error = result.expect_err("unrelated redefinition must remain diagnosed");
        assert!(error.contains("USER_VALUE"), "{error}");
        assert!(error.contains("redefined"), "{error}");
    }

    #[test]
    fn unmodified_musl_strcasestr_preprocesses_with_cli_gnu_source() {
        if !cfg!(target_os = "linux") || !Path::new("/usr/include/string.h").is_file() {
            return;
        }
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/musl-s10/string/strcasestr.c");
        let output = file(&source, &[
            OsString::from("-E"), OsString::from("-D_GNU_SOURCE")
        ]).expect("unmodified musl strcasestr must preprocess");
        assert!(output.contains("strcasestr"), "{output}");
    }

    #[test]
    fn hosted_linux_system_stdio_header_is_discovered() {
        // This is a preprocessor-only smoke test; Mini-C's C frontend
        // may still reject language constructs in the unmodified header.
        if !cfg!(target_os = "linux") || !Path::new("/usr/include/stdio.h").is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-host-stdio-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.c");
        std::fs::write(&root, "#include <stdio.h>\nint main(void) { return 0; }\n").unwrap();
        let result = file(&root, &[OsString::from("-E")]);
        let _ = std::fs::remove_dir_all(dir);
        let output = result.unwrap();
        assert!(output.contains("printf"), "stdio declarations missing");
        assert!(output.contains("main"), "user source lost");
    }

    #[test]
    fn nostdinc_skips_implicit_system_header_search() {
        if !cfg!(target_os = "linux") || !Path::new("/usr/include/stdio.h").is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-no-stdinc-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("main.c");
        std::fs::write(&root, "#include <stdio.h>\n").unwrap();
        let result = file(&root, &[
            OsString::from("-E"), OsString::from("-nostdinc"),
        ]);
        let _ = std::fs::remove_dir_all(dir);
        let failure = result.unwrap_err();
        assert!(failure.contains("stdio.h"), "{failure}");
    }

    #[test]
    fn batch_adapter_emits_logical_spellings_for_spliced_literals() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-splice-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("splice.c");
        std::fs::write(&src, concat!(
            "int f(void) {\n",
            "    const char *s = \"abc\\\ndef\";\n",
            "    const char *t = \"x\\\r\ny\";\n",
            "    return s[3] == 'd' && s[6] == 0;\n",
            "}\n",
        )).unwrap();
        let result = file(&src, &[OsString::from("-E"), OsString::from("-nostdinc")]);
        let _ = std::fs::remove_dir_all(&dir);
        let output = result.unwrap();
        // C99 §5.1.1.2 phase 2: the emitted text must carry the logical
        // spelling, with no raw backslash-newline left inside a literal
        // (#10650), and the downstream Mini-C lexer must accept it.
        assert!(output.contains("\"abcdef\""), "{output}");
        assert!(output.contains("\"xy\""), "{output}");
        assert!(!output.contains("\\\n"), "raw splice leaked: {output}");
        assert!(!output.contains("\\\r"), "raw CRLF splice leaked: {output}");
        let tokens = mini_c_syntax::lexer::scan(&output).unwrap();
        let values: Vec<_> = tokens.iter().map(|t| t.text).collect();
        assert!(values.contains(&"\"abcdef\""), "{values:?}");
        assert!(values.contains(&"\"xy\""), "{values:?}");
    }

    #[test]
    fn internal_cpp_matches_external_cpp_on_spliced_string_literals() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-splice-parity-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("splice.c");
        std::fs::write(&src, concat!(
            "#define GREETING \"hello\\\n world\"\n",
            "const char *a = \"abc\\\ndef\";\n",
            "const char *b = GREETING;\n",
            "const char *c = \"q\\\n\\\"r\";\n",
            "int main(void) { return a[3] == 'd' && b[5] == ' ' && c[1] == 'q'; }\n",
        )).unwrap();
        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        let internal = file(&src, &args);
        let external = crate::file(&src, &crate::Config {
            executable: OsString::from("cc"),
            args: args.to_vec(),
        });
        let _ = std::fs::remove_dir_all(&dir);
        let internal = internal.unwrap();
        let external = match external {
            Ok(text) => text,
            // No host C preprocessor available: parity cannot be checked.
            Err(crate::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => panic!("external cc -E failed: {e}"),
        };
        let scan = |text: &str| {
            mini_c_syntax::lexer::scan(text).unwrap().iter()
                .map(|t| t.text.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(scan(&internal), scan(&external));
    }

    #[test]
    fn bare_function_like_macro_origins_match_gcc_in_batch_and_stream() {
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
            "mini-c-rcc-bare-macro-parity-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("bare.c");
        std::fs::write(&root, &source).unwrap();
        let args = [OsString::from("-E"), OsString::from("-std=c11"),
            OsString::from("-nostdinc")];
        let untracked = file(&root, &args).expect("untracked internal CPP");
        let (tracked, origins) = file_with_origins(&root, &args).expect("tracked internal CPP");
        let streamed = stream::start(&root, &args)
            .expect("start internal stream")
            .collect::<Result<Vec<_>, _>>()
            .expect("streaming internal CPP");
        let external = crate::file(&root, &crate::Config {
            executable: OsString::from("cc"),
            args: args.to_vec(),
        });
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(untracked, tracked, "source-origin tracking must not change output");
        let scan = |text: &str| {
            mini_c_syntax::lexer::scan(text).expect("scan preprocessed output").into_iter()
                .map(|token| token.text.to_string()).collect::<Vec<_>>()
        };
        let batch_tokens = scan(&tracked);
        assert_eq!(batch_tokens.iter().filter(|token| token.as_str() == "WIDE").count(),
            BARE_USES + 1, "bare WIDE uses must survive preprocessing");
        assert_eq!(batch_tokens.iter().filter(|token| token.as_str() == "ZERO").count(),
            2, "bare zero-parameter names must survive preprocessing");
        let stream_tokens: Vec<_> = streamed.iter()
            .map(|token| token.spelling.to_string()).collect();
        assert_eq!(stream_tokens, batch_tokens, "batch/stream token parity");

        let wide_source = source.find("int (*WIDE)").unwrap() + "int (*".len();
        let first_wide = tracked.find("WIDE").expect("bare WIDE token in output");
        let wide_origin = origins.lookup(first_wide).expect("bare WIDE origin");
        assert!(wide_origin.expansion.is_none(), "bare macro created a trace frame");
        assert_eq!(wide_origin.source_start, wide_source,
            "bare macro must keep its original source span");
        let wide_tokens: Vec<_> = streamed.iter()
            .filter(|token| token.spelling.as_ref() == "WIDE")
            .collect();
        assert_eq!(wide_tokens.len(), BARE_USES + 1);
        assert!(wide_tokens.iter().all(|token| token.expansion.is_none()));
        assert!(streamed.iter().any(|token| token.spelling.as_ref() == "17"
            && token.expansion.as_ref().is_some_and(|frame| frame.name.as_ref() == "OBJ")));
        assert!(streamed.iter().any(|token| token.spelling.as_ref() == "9"
            && token.expansion.as_ref().is_some_and(|frame| frame.name.as_ref() == "ZERO")));
        let scale = streamed.iter().find(|token| token.spelling.as_ref() == "*"
            && token.expansion.as_ref().is_some_and(|frame| frame.name.as_ref() == "SCALE"))
            .expect("confirmed function-like invocation trace");
        assert_eq!(scale.expansion.as_ref().unwrap().invocation.start,
            source.rfind("SCALE(x)").unwrap());

        match external {
            Ok(text) => assert_eq!(scan(&text), batch_tokens, "host cc -E token parity"),
            Err(crate::Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("host cc -E failed: {error}"),
        }
    }

    #[test]
    fn object_function_macro_expansion_and_conditions() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("main.c");
        std::fs::write(&src, "#define INC(x) ((x)+1)\n\
            #define VAL 17\n\
            #if VAL==17\n\
            int result=INC(VAL);\n\
            #else\n\
            #error bad conditional\n\
            #endif\n").unwrap();
        let result = file(&src, &[OsString::from("-E")]);
        let _ = std::fs::remove_dir_all(&dir);
        let output = result.unwrap();
        let tokens = mini_c_syntax::lexer::scan(&output).unwrap();
        let values: Vec<_> = tokens.iter().map(|t| t.text).collect();
        assert_eq!(values,
            ["int","result","=","(","(","17",")","+","1",")",";"]);
    }

    #[test]
    fn rejects_invalid_directives_without_returning_partial_source() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-negative-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("invalid.c");
        std::fs::write(&src, "#if 1\n#error deliberately-invalid\n#endif\nint x;\n").unwrap();
        let result = file(&src, &[OsString::from("-E")]);
        let _ = std::fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        assert!(error.contains("deliberately-invalid"), "{error}");
    }

    #[test]
    fn multiline_macro_stringification_matches_gcc_in_batch_and_stream() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-stringify-newline-{}-{}",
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
        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        let batch = file(&root, &args);
        let streamed = stream::start(&root, &args)
            .expect("start streaming internal CPP")
            .collect::<Result<Vec<_>, _>>();
        std::fs::remove_dir_all(dir).unwrap();

        let output = batch.expect("batch internal CPP");
        for literal in [
            "\"alpha beta\"", "\"alphabeta\"", "\"alpha +beta\"", "\"alpha+ beta\"",
            "\"( alpha)\"", "\"alpha +\"", "\"alpha\"",
        ] {
            let occurrences = expected.iter().filter(|item| **item == literal).count();
            assert_eq!(output.matches(literal).count(), occurrences, "{literal} in {output}");
        }
        assert!(!output.contains("\"alpha  beta\""), "{output}");
        assert!(!output.contains("\"alpha ID(beta)\""), "{output}");

        let streamed = streamed.expect("streaming internal CPP");
        let literals: Vec<&str> = streamed.iter()
            .map(|token| token.spelling.as_ref())
            .filter(|spelling| spelling.starts_with('"'))
            .collect();
        assert_eq!(literals.as_slice(), &expected[..]);
    }

    #[test]
    fn line_directive_filename_escapes_match_gcc_in_batch_and_stream() {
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
#define FNAME "macro\\name.h"
#line 16 FNAME
const char *macro = __FILE__;
"#).unwrap();
        let args = [OsString::from("-E"), OsString::from("-nostdinc")];
        let batch = file(&root, &args);
        let streamed = stream::start(&root, &args)
            .expect("start streaming internal CPP")
            .collect::<Result<Vec<_>, _>>();
        std::fs::remove_dir_all(dir).unwrap();
        let output = batch.expect("batch internal CPP");
        for (marker, literal) in [
            ("# 10 \"a\\\\b.h\"\n", "\"a\\\\b.h\""),
            ("# 12 \"a\\\"b.h\"\n", "\"a\\\"b.h\""),
            ("# 14 \"tail\\\"\"\n", "\"tail\\\"\""),
            ("# 16 \"macro\\\\name.h\"\n", "\"macro\\\\name.h\""),
        ] {
            assert!(output.contains(marker), "missing marker {marker:?} in {output}");
            assert!(output.contains(literal), "missing literal {literal:?} in {output}");
        }
        assert!(!output.contains("\"a\\\\\\\\b.h\""), "double-escaped batch filename: {output}");

        let streamed = streamed.expect("streaming internal CPP");
        let spellings: Vec<&str> = streamed.iter().map(|tok| tok.spelling.as_ref()).collect();
        for expected in ["\"a\\\\b.h\"", "\"a\\\"b.h\"", "\"tail\\\"\"", "\"macro\\\\name.h\""] {
            assert!(spellings.contains(&expected), "missing streaming token {expected:?}: {spellings:?}");
        }
        assert!(!spellings.contains(&"\"a\\\\\\\\b.h\""), "double-escaped streaming filename");
        for (name, file, line) in [
            ("path", "a\\b.h", 10),
            ("quoted", "a\"b.h", 12),
            ("tail", "tail\"", 14),
            ("macro", "macro\\name.h", 16),
        ] {
            let token = streamed.iter().find(|tok| tok.spelling.as_ref() == name)
                .unwrap_or_else(|| panic!("missing token {name}"));
            assert_eq!(token.file.as_ref(), file, "logical file for {name}");
            assert_eq!(token.line as usize, line, "logical line for {name}");
        }
    }

    #[test]
    fn line_directives_preserve_virtual_filenames_and_logical_lines() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-line-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("line.c");
        std::fs::write(&src,
            "#line 45 \"generated name.c\"\nint first;\n#line 100\nint second;\n",
        ).unwrap();
        let result = file(&src, &[OsString::from("-E")]);
        let _ = std::fs::remove_dir_all(&dir);
        let output = result.unwrap();
        let mapping = crate::source_map::SourceMap::from_preprocessed(&output,
            src.to_str().unwrap());
        assert_eq!(mapping.origin(output.find("first").unwrap()),
            &crate::source_map::Origin {
                file: "generated name.c".into(), line: 45,
            });
        assert_eq!(mapping.origin(output.find("second").unwrap()),
            &crate::source_map::Origin {
                file: "generated name.c".into(), line: 100,
            });
    }

    #[test]
    fn preprocessor_errors_respect_line_directive_overrides() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-error-line-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("unit.c");
        std::fs::write(&src,
            "#line 123 \"generated.c\"\n#error expected_diagnostic\n",
        ).unwrap();
        let result = file(&src, &[OsString::from("-E")]);
        let _ = std::fs::remove_dir_all(dir);
        let error = result.unwrap_err();
        assert!(error.contains("generated.c:123:"), "{error}");
        assert!(error.contains("expected_diagnostic"), "{error}");
    }

    #[test]
    fn invalid_directive_in_nested_header_reports_original_file_and_line() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-location-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("unit.c");
        let header = dir.join("broken.h");
        std::fs::write(&src, "#include \"broken.h\"\n").unwrap();
        std::fs::write(&header, "int fine;\n#error include_failure\n").unwrap();
        let result = file(&src, &[OsString::from("-E")]);
        let _ = std::fs::remove_dir_all(dir);
        let failure = result.unwrap_err();
        assert!(failure.contains("broken.h:2:"), "{failure}");
        assert!(failure.contains("include_failure"), "{failure}");
    }

    #[test]
    fn header_source_locations_and_command_line_flags() {
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-header-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let inc = dir.join("include with spaces");
        std::fs::create_dir_all(&inc).unwrap();
        std::fs::write(inc.join("values.h"),
            "#ifndef VALUES_H\n#define VALUES_H\n#define VALUE 17\nint from_header;\n#endif\n").unwrap();
        let src = dir.join("root.c");
        std::fs::write(&src, "#include <values.h>\nint val=VALUE;\n").unwrap();
        let args = [
            OsString::from("-E"),
            OsString::from(format!("-I{}", inc.display())),
            OsString::from("-DOTHER=23"),
            OsString::from("-UOLD"),
        ];
        let result = file(&src, &args);
        let _ = std::fs::remove_dir_all(&dir);
        let output = result.unwrap();
        assert!(output.contains("from_header"), "{output}");
        assert!(output.contains("\""), "{output}");
        let map = crate::source_map::SourceMap::from_preprocessed(
            &output, src.to_str().unwrap(),
        );
        let origin = map.origin(output.find("from_header").unwrap());
        assert!(origin.file.ends_with("values.h"), "{origin:?}");
        assert_eq!(origin.line, 4);
        let tokens = mini_c_syntax::lexer::scan(&output).unwrap();
        assert!(tokens.iter().any(|tok| tok.text == "17"));
    }

    #[test]
    fn language_standard_options_select_matching_predefined_version() {
        assert_eq!(
            options_from_args(&[OsString::from("-E")]).unwrap().language_standard,
            mini_c_pp_engine::session::LanguageStandard::C99,
        );
        for (flag, expected, version) in [
            ("-std=c99", mini_c_pp_engine::session::LanguageStandard::C99, "199901L"),
            ("-std=gnu99", mini_c_pp_engine::session::LanguageStandard::C99, "199901L"),
            ("-std=c11", mini_c_pp_engine::session::LanguageStandard::C11, "201112L"),
            ("-std=gnu11", mini_c_pp_engine::session::LanguageStandard::C11, "201112L"),
            ("-std=c17", mini_c_pp_engine::session::LanguageStandard::C17, "201710L"),
            ("-std=gnu17", mini_c_pp_engine::session::LanguageStandard::C17, "201710L"),
            ("-std=c18", mini_c_pp_engine::session::LanguageStandard::C17, "201710L"),
            ("-std=gnu18", mini_c_pp_engine::session::LanguageStandard::C17, "201710L"),
        ] {
            let opts = options_from_args(&[OsString::from(flag)]).unwrap();
            assert_eq!(opts.language_standard, expected, "{flag}");
            let dump = predefined_macro_dump(&[
                OsString::from("--cpp-target=x86_64"),
                OsString::from("-nostdinc"),
                OsString::from(flag),
            ]).unwrap();
            let line = format!("#define __STDC_VERSION__ {version}");
            assert!(dump.lines().any(|entry| entry == line), "{flag}: {dump}");
        }
        let error = options_from_args(&[OsString::from("-std=c23")]).unwrap_err();
        assert!(error.contains("unsupported internal preprocessor option"), "{error}");
    }

    #[test]
    fn line_marker_path_shadowing_matches_host_cpp_in_batch_and_stream() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-line-shadow-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let header = dir.join("decl.h");
        std::fs::write(&header,
            "#ifndef DECL_H\n#define DECL_H\nint declaration_from_real_header(void);\n#endif\n"
        ).unwrap();
        let p = header.to_string_lossy();
        let args = vec![OsString::from("-E"), OsString::from("-nostdinc")];
        let sources = [
            ("before", format!("#line 7 \"{p}\"\n#include \"{p}\"\n#include \"{p}\"\n"), 1usize),
            ("after", format!(
                "#include \"{p}\"\n#line 20 \"{p}\"\n#undef DECL_H\n#include \"{p}\"\n"
            ), 2usize),
        ];
        for (label, source, expected) in sources {
            let root = dir.join(format!("{label}.c"));
            std::fs::write(&root, source).unwrap();
            let batch = file(&root, &args).expect("batch preprocessor");
            let batch_tokens: Vec<String> = mini_c_syntax::lexer::scan(&batch)
                .expect("scan batch output")
                .into_iter().map(|token| token.text.to_string()).collect();
            assert_eq!(
                batch_tokens.iter().filter(|token| *token == "declaration_from_real_header").count(),
                expected, "{label}: {batch}"
            );
            let stream_tokens: Vec<String> = stream::start(&root, &args)
                .expect("start stream")
                .map(|token| token.expect("stream token").spelling.to_string())
                .collect();
            assert_eq!(stream_tokens, batch_tokens, "{label} batch/stream parity");
            match crate::file(&root, &crate::Config {
                executable: OsString::from("cc"), args: args.clone(),
            }) {
                Ok(text) => {
                    let external_tokens: Vec<String> = mini_c_syntax::lexer::scan(&text)
                        .expect("scan host cc output")
                        .into_iter().map(|token| token.text.to_string()).collect();
                    assert_eq!(external_tokens, batch_tokens, "{label} host cc parity");
                }
                Err(crate::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("host cc -E failed: {error}"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_marker_path_unterminated_guard_diagnoses_real_header_in_batch_and_stream() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-line-unterminated-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let header = dir.join("unterminated.h");
        std::fs::write(&header,
            "#ifndef UNTERMINATED_H\n#define UNTERMINATED_H\nint from_unterminated_guard;\n"
        ).unwrap();
        let p = header.to_string_lossy();
        let root = dir.join("main.c");
        std::fs::write(&root, format!("#line 7 \"{p}\"\n#include \"{p}\"\n")).unwrap();
        let args = vec![OsString::from("-E"), OsString::from("-nostdinc")];

        let batch = file(&root, &args).expect_err("batch must diagnose");
        assert!(batch.contains("missing `#endif`"), "{batch}");
        assert!(batch.contains("unterminated.h:1"), "{batch}");

        let stream_error = stream::start(&root, &args)
            .expect("start stream")
            .filter_map(Result::err)
            .next()
            .expect("stream error");
        assert!(stream_error.contains("missing `#endif`"), "{stream_error}");
        assert!(stream_error.contains("unterminated.h:1"), "{stream_error}");

        match crate::file(&root, &crate::Config {
            executable: OsString::from("cc"), args,
        }) {
            Ok(text) => panic!("host cc unexpectedly accepted unterminated guard: {text}"),
            Err(crate::Error::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(crate::Error::Failed { stderr, .. }) => {
                assert!(stderr.contains("unterminated"), "{stderr}");
            }
            Err(error) => panic!("unexpected host cc error: {error}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_state_does_not_leak_between_unguarded_inclusions_in_batch_and_stream() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let dir = std::env::temp_dir().join(format!(
            "mini-c-rcc-line-state-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("repeat.h"),
            "#ifdef MAP_LINES\n#line 1000\n#endif\n__LINE__\n").unwrap();
        std::fs::write(dir.join("lower.h"),
            "#if !defined(FIRST_VISIT)\n#line 50\n#endif\n\
             #ifdef MAP_LINES\n#line 1000\n#endif\n__LINE__\n"
        ).unwrap();
        let names = dir.join("names.h");
        std::fs::write(&names,
            "#ifdef MAP_LINES\n#line 100 \"generated.h\"\n#endif\n#line 200\n__FILE__ __LINE__\n"
        ).unwrap();
        std::fs::write(dir.join("inner.h"),
            "#line 200 \"inner_virtual.h\"\n__LINE__ __FILE__\n").unwrap();
        std::fs::write(dir.join("outer.h"),
            "#line 100 \"outer_virtual.h\"\n__LINE__ __FILE__\n#include \"inner.h\"\n__LINE__ __FILE__\n"
        ).unwrap();
        let p = names.to_string_lossy();
        let fixtures = [
            ("repeat.c",
             "#define MAP_LINES\n#include \"repeat.h\"\n#undef MAP_LINES\n#include \"repeat.h\"\n".to_owned(),
             vec!["1001".to_owned(), "4".to_owned()]),
            ("lower.c",
             "#define MAP_LINES\n#define FIRST_VISIT\n#include \"lower.h\"\n\
              #undef MAP_LINES\n#undef FIRST_VISIT\n#include \"lower.h\"\n".to_owned(),
             vec!["1001".to_owned(), "54".to_owned()]),
            ("names.c",
             "#define MAP_LINES\n#include \"names.h\"\n#undef MAP_LINES\n#include \"names.h\"\n".to_owned(),
             vec!["\"generated.h\"".to_owned(), "200".to_owned(), format!("\"{p}\""), "200".to_owned()]),
            ("nested.c", "#include \"outer.h\"\n".to_owned(),
             vec!["100", "\"outer_virtual.h\"", "200", "\"inner_virtual.h\"", "102", "\"outer_virtual.h\""]
                 .into_iter().map(str::to_owned).collect()),
        ];
        let args = vec![
            OsString::from("-E"), OsString::from("-nostdinc"),
            OsString::from(format!("-I{}", dir.display())),
        ];
        for (label, source, expected) in fixtures {
            let root = dir.join(label);
            std::fs::write(&root, source).unwrap();
            let batch = file(&root, &args).expect("batch preprocessor");
            let batch_tokens: Vec<String> = mini_c_syntax::lexer::scan(&batch)
                .expect("scan batch output")
                .into_iter().map(|token| token.text.to_string()).collect();
            assert_eq!(batch_tokens, expected, "{label}: {batch}");
            let stream_tokens: Vec<String> = stream::start(&root, &args)
                .expect("start stream")
                .map(|token| token.expect("stream token").spelling.to_string())
                .collect();
            assert_eq!(stream_tokens, batch_tokens, "{label} batch/stream parity");
            match crate::file(&root, &crate::Config {
                executable: OsString::from("cc"), args: args.clone(),
            }) {
                Ok(text) => {
                    let external_tokens: Vec<String> = mini_c_syntax::lexer::scan(&text)
                        .expect("scan host cc output")
                        .into_iter().map(|token| token.text.to_string()).collect();
                    assert_eq!(external_tokens, batch_tokens, "{label} host cc parity");
                }
                Err(crate::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("host cc -E failed: {error}"),
            }
        }

        let diag_header = dir.join("diag.h");
        std::fs::write(&diag_header,
            "#ifdef MAP_LINES\n#line 100 \"generated.h\"\n#endif\n#line 200\n\
             #if defined(MAP_LINES)\nextern int ok_first;\n#else\n#error leaked_file\n#endif\n"
        ).unwrap();
        let root = dir.join("diag.c");
        std::fs::write(&root,
            "#define MAP_LINES\n#include \"diag.h\"\n#undef MAP_LINES\n#include \"diag.h\"\n"
        ).unwrap();
        let expected_location = format!("{}:203", diag_header.display());
        let batch_error = file(&root, &args).expect_err("batch must diagnose");
        assert!(batch_error.contains(&expected_location), "{batch_error}");
        assert!(!batch_error.contains("generated.h"), "{batch_error}");
        let stream_error = stream::start(&root, &args)
            .expect("start stream")
            .filter_map(Result::err)
            .next()
            .expect("stream error");
        assert!(stream_error.contains(&expected_location), "{stream_error}");
        assert!(!stream_error.contains("generated.h"), "{stream_error}");
        match crate::file(&root, &crate::Config {
            executable: OsString::from("cc"), args,
        }) {
            Ok(text) => panic!("host cc unexpectedly accepted leaked #error: {text}"),
            Err(crate::Error::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(crate::Error::Failed { stderr, .. }) => {
                assert!(stderr.contains(&expected_location), "{stderr}");
                assert!(!stderr.contains("generated.h"), "{stderr}");
            }
            Err(error) => panic!("unexpected host cc error: {error}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
