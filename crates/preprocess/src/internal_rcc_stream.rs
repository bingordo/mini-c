//! Bounded, cancellation-aware internal CPP token delivery.
//!
//! This is an opt-in bridge for incremental parser integration. The worker
//! owns all rcc session state, while the consumer owns individual spellings;
//! no source-map borrow or whole expanded output String crosses threads.
use super::options_from_args;
use crate::token_origins::{MacroOrigin, SourceSite};
use mini_c_pp_engine::diagnostics::Level;
use mini_c_pp_engine::lexer::PpTokenKind;
use mini_c_pp_engine::session::Session;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

const TOKENS_PER_BATCH: usize = 128;
const CHANNEL_BATCHES: usize = 2;

/// An expanded token with a stable owned spelling and its logical origin.
/// Source-map buffers can be released without invalidating this token.
#[derive(Debug, Clone)]
pub struct OwnedPpToken {
    pub spelling: Arc<str>,
    pub file: Arc<str>,
    pub line: u32,
    pub column: usize,
    pub site: SourceSite,
    pub expansion: Option<Arc<MacroOrigin>>,
}

enum Message {
    Tokens(Vec<OwnedPpToken>),
    Diagnostic(mini_c_pp_engine::DiagnosticPragmaEvent),
    Pack(mini_c_pp_engine::PackPragmaEvent),
    Error(String),
    Complete,
}

/// One-shot bounded stream of independently owned expanded tokens.
///
/// At most two queued batches of 128 tokens plus the consumer's current
/// batch are held by the channel. Active macro expansions and source-map
/// buffers still have their existing separate limits.
pub struct TokenStream {
    receiver: Option<mpsc::Receiver<Message>>,
    pending: VecDeque<OwnedPpToken>,
    worker: Option<JoinHandle<()>>,
    finished: bool,
    diagnostic_events: Vec<mini_c_pp_engine::DiagnosticPragmaEvent>,
    pack_events: Vec<mini_c_pp_engine::PackPragmaEvent>,
}

impl TokenStream {
    /// Take events preceding the most recently delivered token (or EOF).
    pub(crate) fn take_diagnostic_events(&mut self) -> Vec<mini_c_pp_engine::DiagnosticPragmaEvent> {
        std::mem::take(&mut self.diagnostic_events)
    }

    /// Take `#pragma pack` events preceding the most recently delivered token (or EOF).
    pub(crate) fn take_pack_events(&mut self) -> Vec<mini_c_pp_engine::PackPragmaEvent> {
        std::mem::take(&mut self.pack_events)
    }
}

impl Iterator for TokenStream {
    type Item = Result<OwnedPpToken, String>;

    fn next(&mut self) -> Option<Self::Item> {
        self.diagnostic_events.clear();
        self.pack_events.clear();
        loop {
            if let Some(token) = self.pending.pop_front() {
                return Some(Ok(token));
            }
            let message = match self.receiver.as_ref()?.recv() {
                Ok(message) => message,
                Err(_) => {
                    // A worker panic or premature disconnect must NEVER
                    // turn a partially preprocessed TU into valid EOF.
                    self.receiver.take();
                    if self.finished { return None; }
                    self.finished = true;
                    return Some(Err("internal CPP worker terminated before completion".into()));
                }
            };
            match message {
                Message::Tokens(tokens) => self.pending = tokens.into(),
                Message::Diagnostic(event) => self.diagnostic_events.push(event),
                Message::Pack(event) => self.pack_events.push(event),
                Message::Error(message) => {
                    self.finished = true;
                    self.receiver.take();
                    return Some(Err(message));
                }
                Message::Complete => {
                    self.finished = true;
                    self.receiver.take();
                    return None;
                }
            }
        }
    }
}

impl Drop for TokenStream {
    fn drop(&mut self) {
        // Disconnect the receiver FIRST. A worker blocked on the bounded
        // channel then observes SendError, requests preprocessor cancel,
        // and exits before the join. Joining with receiver live deadlocks.
        self.receiver.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Start bounded, pull-consumable preprocessing. The only permitted worker
/// is a per-invocation OS thread; dropping the iterator stops it.
pub fn start(path: &Path, args: &[OsString]) -> Result<TokenStream, String> {
    let path = path.to_path_buf();
    let args = args.to_vec();
    let (sender, receiver) = mpsc::sync_channel(CHANNEL_BATCHES);
    let worker = thread::Builder::new()
        .name("mini-c-internal-cpp".to_owned())
        .spawn(move || {
            // Keep one sender alive until the worker has reported a final
            // failure (or dropped it on success).
            match produce(&path, &args, &sender) {
                Ok(()) => { let _ = sender.send(Message::Complete); }
                Err(error) => { let _ = sender.send(Message::Error(error)); }
            }
        })
        .map_err(|err| format!("cannot launch internal CPP worker: {err}"))?;
    Ok(TokenStream {
        receiver: Some(receiver),
        pending: VecDeque::new(),
        worker: Some(worker),
        finished: false,
        diagnostic_events: Vec::new(),
        pack_events: Vec::new(),
    })
}

fn format_error_diagnostics(
    pp: &mini_c_pp_engine::Preprocessor<'_>,
    captured: &mini_c_pp_engine::diagnostics::CaptureEmitter,
) -> Result<Vec<String>, String> {
    let map = pp.session.source_map.read()
        .map_err(|e| format!("internal source map lock poisoned: {e}"))?;
    Ok(captured.diagnostics().into_iter()
        .filter(|d| matches!(d.level, Level::Error | Level::Bug))
        .map(|d| {
            let location = d.labels.iter().find(|label| label.primary)
                .or_else(|| d.labels.first())
                .and_then(|label| {
                    if label.span.file.0 == u32::MAX { return None; }
                    let name = pp.line_overrides.effective_file(
                        &map, label.span.file, label.span.lo,
                    );
                    let line = pp.line_overrides.effective_line(
                        &map, label.span.file, label.span.lo,
                    );
                    let position = map.lookup_line_col(label.span.file, label.span.lo);
                    Some(format!(
                        "{}:{line}:{}: ",
                        map.file(name).name.display(),
                        position.col,
                    ))
                }).unwrap_or_default();
            match d.code {
                Some(code) => format!("{location}error[{code}]: {}", d.message),
                None => format!("{location}error: {}", d.message),
            }
        })
        .collect())
}

fn produce(path: &Path, args: &[OsString], sender: &mpsc::SyncSender<Message>)
    -> Result<(), String>
{
    let restricted = args.iter().any(|arg| arg == "--cpp-restricted-preview");
    let cpp_args: Vec<_> = args.iter().filter(|arg| *arg != "--cpp-restricted-preview").cloned().collect();
    let opts = options_from_args(&cpp_args)?;
    let (mut session, captured) = Session::for_test();
    session.opts = opts;
    // Register the physical identity before reading; the preprocessing
    // scanner loads lexical windows on demand.
    let root = session.source_map.write()
        .map_err(|_| "internal source map lock poisoned")?
        .add_stream_file(path.to_path_buf());

    let mut pp = mini_c_pp_engine::Preprocessor::new(&mut session);
    if restricted { pp.restrict_preview_directives(); }
    pp.enable_large_streaming_inputs();
    pp.enable_header_reclamation();
    pp.enable_expansion_traces();
    pp.enable_diagnostic_events();
    pp.enable_pack_events();
    let mut by_file: HashMap<u32, Arc<str>> = HashMap::new();
    let mut buffered = Vec::with_capacity(TOKENS_PER_BATCH);
    let mut output_error = None;
    let mut disconnected = false;

    pp.run_with_context_sink(root, &mut |context, chunk| {
        if output_error.is_some() || disconnected {
            context.request_cancel();
            return;
        }
        // A malformed macro invocation can emit a recovery identifier that
        // makes a streaming parser fail before it reaches the trailing
        // preprocessor error. Report newly captured errors before any
        // recovery tokens from this chunk so the real diagnostic is retained.
        let errors = match format_error_diagnostics(context, &captured) {
            Ok(errors) => errors,
            Err(error) => {
                output_error = Some(error);
                context.request_cancel();
                return;
            }
        };
        if !errors.is_empty() {
            output_error = Some(errors.join("\n"));
            context.request_cancel();
            return;
        }
        let map = match context.session.source_map.read() {
            Ok(map) => map,
            Err(e) => {
                output_error = Some(format!("internal source map lock poisoned: {e}"));
                context.request_cancel();
                return;
            }
        };
        let mut frame_cache = HashMap::new();
        let mut events = context.diagnostic_events().iter().peekable();
        let mut pack_events = context.pack_events().iter().peekable();
        // Flush preceding tokens before each event; channel order is source order.
        let send_event = |buffered: &mut Vec<OwnedPpToken>, event: &mini_c_pp_engine::DiagnosticPragmaEvent| {
            (buffered.is_empty() || sender.send(Message::Tokens(std::mem::take(buffered))).is_ok())
                && sender.send(Message::Diagnostic(event.clone())).is_ok()
        };
        let send_pack = |buffered: &mut Vec<OwnedPpToken>, event: mini_c_pp_engine::PackPragmaEvent| {
            (buffered.is_empty() || sender.send(Message::Tokens(std::mem::take(buffered))).is_ok())
                && sender.send(Message::Pack(event)).is_ok()
        };
        for (index, token) in chunk.into_iter().enumerate() {
            while events.peek().is_some_and(|(position, _)| *position == index) {
                let (_, event) = events.next().expect("peeked event");
                if !send_event(&mut buffered, event) {
                    disconnected = true;
                    context.request_cancel();
                    return;
                }
            }
            while pack_events.peek().is_some_and(|(position, _)| *position == index) {
                let (_, event) = pack_events.next().expect("peeked pack event");
                if !send_pack(&mut buffered, *event) {
                    disconnected = true;
                    context.request_cancel();
                    return;
                }
            }
            if matches!(token.kind,
                PpTokenKind::Whitespace | PpTokenKind::Newline | PpTokenKind::Eof)
            {
                continue;
            }
            let physical = map.file(token.span.file);
            let start = token.span.lo.0 as usize;
            let end = token.span.hi.0 as usize;
            let Some(raw) = physical.source_slice(start..end) else {
                output_error = Some("preprocessor returned an invalid token span".into());
                context.request_cancel();
                break;
            };
            // C99 §5.1.1.2 phase 2 splices backslash-newline before
            // tokenization, and token spans keep physical byte ranges, so
            // the logical spelling recovered from a span must drop any
            // splice bytes it covers (#10650). SourceSite keeps the
            // physical start/end so diagnostics still map to the origin.
            // Avoid allocating an intermediate String for ordinary tokens.
            let spelling: Arc<str> = if !raw.contains('\\') && !raw.contains("??") {
                Arc::from(raw)
            } else {
                Arc::from(mini_c_pp_engine::lexer::strip_line_splices(raw))
            };
            let (start_rel, end_rel) =
                crate::token_origins::logical_physical_bounds(raw, spelling.len());
            let logical_lo = start + start_rel;
            let logical_hi = start + end_rel;
            let (Ok(logical_lo32), Ok(logical_hi32)) =
                (u32::try_from(logical_lo), u32::try_from(logical_hi)) else {
                    output_error = Some("preprocessor token span exceeds source size".into());
                    context.request_cancel();
                    break;
                };
            let mut logical_span = token.span;
            logical_span.lo.0 = logical_lo32;
            logical_span.hi.0 = logical_hi32;
            let logical_file = context.line_overrides.effective_file(
                &map, token.span.file, logical_span.lo,
            );
            let file = by_file.entry(logical_file.0).or_insert_with(|| {
                Arc::<str>::from(map.file(logical_file).name.to_string_lossy().as_ref())
            }).clone();
            let line = context.line_overrides.effective_line(
                &map, token.span.file, logical_span.lo,
            );
            let column = map.lookup_line_col(token.span.file, logical_span.lo).col as usize;
            let expansion = capture_expansion!(context, &map, index, frame_cache);
            let Some((source, start, end)) = physical.source_origin(logical_lo..logical_hi) else {
                output_error = Some("preprocessor returned an invalid source origin".into());
                context.request_cancel();
                break;
            };
            let site = SourceSite {
                file: file.clone(), line: line as usize, source, start, end,
            };
            buffered.push(OwnedPpToken {
                spelling, file, line, column, site, expansion,
            });
            if buffered.len() == TOKENS_PER_BATCH &&
                sender.send(Message::Tokens(std::mem::take(&mut buffered))).is_err()
            {
                disconnected = true;
                context.request_cancel();
                break;
            }
        }
        if !disconnected && output_error.is_none() {
            for (_, event) in events {
                if !send_event(&mut buffered, event) {
                    disconnected = true;
                    context.request_cancel();
                    return;
                }
            }
            for (_, event) in pack_events {
                if !send_pack(&mut buffered, *event) {
                    disconnected = true;
                    context.request_cancel();
                    return;
                }
            }
        }
        // Directive boundaries and macro-free chunks are useful natural
        // delivery points even when fewer than 128 tokens were emitted.
        if !buffered.is_empty() && !disconnected && output_error.is_none() &&
            sender.send(Message::Tokens(std::mem::take(&mut buffered))).is_err()
        {
            disconnected = true;
            context.request_cancel();
        }
    });
    if disconnected {
        // The parser has been dropped (possibly after a syntax error).
        return Ok(());
    }
    if let Some(error) = output_error {
        return Err(error);
    }
    let errors = format_error_diagnostics(&pp, &captured)?;
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    if !buffered.is_empty() {
        let _ = sender.send(Message::Tokens(buffered));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::path::PathBuf;

    fn directory() -> PathBuf {
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(
            format!("mini-c-cpp-stream-{}-{unique}", std::process::id())
        );
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rv64_directives_are_validated_in_active_stream_including_headers() {
        let dir = directory();
        let root = dir.join("root.c");
        let header = dir.join("local.h");
        let args = [OsString::from("--cpp-target=rv64izba"), OsString::from("-nostdinc"),
            OsString::from("--cpp-restricted-preview")];
        for (source, included, expected) in [
            ("#include \"local.h\"\nint x;\n", "#pragma pack(1)\n", Some("#pragma")),
            ("#define P _Pragma(\"pack(1)\")\nP\nint x;\n", "", Some("#pragma")),
            ("#warning unsupported\nint x;\n", "", Some("#warning")),
            ("#define W warning\n#W unsupported\nint x;\n", "", Some("unknown")),
            ("#define X include_next\n#X \"local.h\"\nint x;\n", "", Some("unknown")),
            ("#include_next \"local.h\"\nint x;\n", "", Some("#include_next")),
            ("#pragma STDC FP_CONTRACT OFF\n#pragma GCC diagnostic push\n#pragma GCC diagnostic pop\n#line 42 \"logical.c\"\nint x = __LINE__;\n", "", None),
            ("#include \"local.h\"\n#include \"local.h\"\n#pragma push_macro(\"A\")\n#define A 1\n#pragma pop_macro(\"A\")\n#ifdef A\n#error macro leaked\n#endif\n#line 42 \"logical.c\"\nint x = __LINE__;\n", "#pragma once\n", None),
            ("#if 0\n#pragma pack(1)\n#endif\n#line 42 \"logical.c\"\nint x = __LINE__;\n", "", None),
        ] {
            std::fs::write(&root, source).unwrap();
            std::fs::write(&header, included).unwrap();
            let result = start(&root, &args).unwrap().collect::<Result<Vec<_>, _>>();
            if let Some(needle) = expected {
                assert!(result.unwrap_err().contains(needle));
            } else {
                let tokens = result.unwrap();
                assert!(tokens.iter().any(|t| t.spelling.as_ref() == "42"));
                assert!(tokens.iter().any(|t| t.spelling.as_ref() == "x" && t.line == 42 && t.file.as_ref() == "logical.c"));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streaming_accepts_root_larger_than_legacy_sixteen_megabytes() {
        let dir = directory();
        let root = dir.join("large.c");
        // A large, but simple, root source proves the streaming worker's
        // own bootstrap budget permits sources above the old 16 MiB cap.
        let mut source = String::from("int answer = 42;\n/*");
        source.extend(std::iter::repeat_n('x', 17 * 1024 * 1024));
        source.push_str("*/\n");
        std::fs::write(&root, source).unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap()
            .map(|token| token.unwrap().spelling.to_string())
            .collect::<Vec<_>>();
        assert_eq!(tokens, ["int", "answer", "=", "42", ";"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bounded_stream_expands_nested_macro_and_includes() {
        let dir = directory();
        let root = dir.join("main.c");
        std::fs::write(dir.join("value.h"), "#define PLUS(x) ((x)+1)\n").unwrap();
        std::fs::write(&root, "#include \"value.h\"\nint answer=PLUS\n(41);\n").unwrap();
        let stream = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")]).unwrap();
        let output = stream.map(|t| t.unwrap().spelling.to_string())
            .collect::<Vec<_>>().join(" ");
        assert!(output.contains("int answer = ( ( 41 ) + 1 ) ;"), "{output}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn root_windows_preserve_splices_directives_and_cross_window_macro_calls() {
        let dir = directory();
        let root = dir.join("root.c");
        let mut source = String::from("#define ADD(a,b) ((a)+(b))\n#define OLD 3\n");
        while source.len() < 63_000 { source.push_str("/* padding padding padding */\n"); }
        source.push_str("int result=ADD(\n");
        while source.len() < 70_000 { source.push('\n'); }
        source.push_str("OLD,\n4);\n#li??/\nne 100 \"generated.c\"\n#define VALUE 8\nint x=VALUE;\n");
        std::fs::write(&root, &source).unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let output = tokens.iter().map(|t| t.spelling.as_ref()).collect::<Vec<_>>();
        assert_eq!(output, ["int", "result", "=", "(", "(", "3", ")", "+", "(", "4", ")", ")", ";",
                            "int", "x", "=", "8", ";"]);
        let x = tokens.iter().find(|t| t.spelling.as_ref() == "x").unwrap();
        assert_eq!(x.file.as_ref(), "generated.c");
        assert_eq!(x.line, 101);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn line_directive_with_multiline_comment_matches_gcc() {
        // GCC maps the physical line after the directive's terminating
        // newline to 200. Clang instead reports 201 for this fixture.
        let dir = directory();
        let root = dir.join("root.c");
        std::fs::write(&root, "#line 200 /* multiline\ncomment */\nint x=__LINE__;\n").unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(tokens.iter().map(|t| t.spelling.as_ref()).collect::<Vec<_>>(),
            ["int", "x", "=", "200", ";"]);
        assert_eq!(tokens[1].line, 200);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compacted_header_keeps_macro_tokens_and_saved_definition_origins() {
        let dir = directory();
        let root = dir.join("main.c");
        let header = dir.join("once.h");
        let padding = "padding ".repeat(16_384);
        std::fs::write(&header, format!(
            "#pragma once\n/*{padding}*/\n#define VALUE 42\n#define F(x) ((x)+VALUE)\n#define SAVED 7\n#pragma push_macro(\"SAVED\")\n#undef SAVED\n#define SAVED 9\n"
        )).unwrap();
        std::fs::write(&root,
            "#include \"once.h\"\n#include \"once.h\"\n#pragma pop_macro(\"SAVED\")\n#if VALUE != 42 || SAVED != 7\n#error lost macro\n#endif\nint x=F(SAVED);\n"
        ).unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let output = tokens.iter().map(|t| t.spelling.as_ref()).collect::<Vec<_>>();
        assert_eq!(output, ["int", "x", "=", "(", "(", "7", ")", "+", "42", ")", ";"]);
        let number = tokens.iter().find(|t| t.spelling.as_ref() == "42").unwrap();
        assert!(number.expansion.is_some());
        let mut trace = number.expansion.as_deref();
        let mut found = false;
        while let Some(frame) = trace {
            if frame.name.as_ref() == "VALUE" {
                let site = frame.definition.as_ref().unwrap();
                assert!(site.file.ends_with("once.h"));
                assert_eq!(site.line, 3);
                assert!(site.excerpt().unwrap().0.contains("#define VALUE 42"));
                assert!(site.source.len() < 1024);
                found = true;
            }
            trace = frame.parent.as_deref();
        }
        assert!(found, "missing compacted macro definition provenance");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streamed_mutual_guards_and_finite_self_include() {
        let dir = directory();
        let root = dir.join("main.c");
        // The prefix crosses several lexical windows before the cycle.
        let padding = "/* padding */\n".repeat(10_000);
        std::fs::write(dir.join("a.h"), format!(
            "#ifndef A\n#define A 3\n{padding}#include \"b.h\"\nint a=A;\n#endif\n"
        )).unwrap();
        std::fs::write(dir.join("b.h"),
            "#ifndef B\n#define B 4\n#include \"a.h\"\nint b=B;\n#endif\n").unwrap();
        std::fs::write(dir.join("self.h"),
            "#ifndef PASS\n#define PASS 1\n#include \"self.h\"\nint outer=PASS;\n#else\nint inner=PASS;\n#endif\n").unwrap();
        std::fs::write(&root,
            "#include \"a.h\"\n#include \"self.h\"\nint values=A+B;\n").unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(tokens.iter().map(|t| t.spelling.as_ref()).collect::<Vec<_>>(),
            ["int", "b", "=", "4", ";", "int", "a", "=", "3", ";",
             "int", "inner", "=", "1", ";", "int", "outer", "=", "1", ";",
             "int", "values", "=", "3", "+", "4", ";"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dollar_identifiers_remain_single_preprocessing_tokens() {
        let dir = directory();
        let root = dir.join("dollar.c");
        std::fs::write(&root,
            "#define V a$b\n#define CAT(a,b) a ## b\nint V; int CAT(c,$d); int $e;\n")
            .unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.spelling.as_ref()).collect::<Vec<_>>(),
            ["int", "a$b", ";", "int", "c$d", ";", "int", "$e", ";"]
        );
        assert!(tokens[1].expansion.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_error_fails_even_after_valid_tokens_were_delivered() {
        let dir = directory();
        let root = dir.join("late.c");
        std::fs::write(&root, "int first;\n#define X 1\nint second;\n#error late_failure\n").unwrap();
        let mut stream = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")]).unwrap();
        let mut seen = 0;
        let mut error = None;
        for token in &mut stream {
            match token {
                Ok(_) => seen += 1,
                Err(message) => { error = Some(message); break; }
            }
        }
        assert!(seen > 0);
        assert!(error.expect("late error must be delivered").contains("late_failure"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn premature_worker_disconnect_is_an_error_not_successful_eof() {
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(sender);
        let mut stream = TokenStream {
            receiver: Some(receiver),
            pending: VecDeque::new(),
            worker: None,
            finished: false,
            diagnostic_events: Vec::new(),
            pack_events: Vec::new(),
        };
        let error = stream.next().unwrap().unwrap_err();
        assert!(error.contains("before completion"), "{error}");
        assert!(stream.next().is_none());
    }

    #[test]
    fn dropping_stream_does_not_deadlock_a_full_queue() {
        let dir = directory();
        let root = dir.join("many.c");
        let mut text = String::new();
        for i in 0..2_000 { text.push_str(&format!("int value_{i} = {i};\n")); }
        std::fs::write(&root, text).unwrap();
        let mut stream = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")]).unwrap();
        assert!(stream.next().is_some());
        drop(stream);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repro_10650_backslash_newline_splice_inside_string_literal() {
        let dir = directory();
        let root = dir.join("splice.c");
        std::fs::write(&root,
            "int f(void) {\n    const char *s = \"abc\\\ndef\";\n    return s[3] == 'd' && s[6] == 0;\n}\n")
            .unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let spellings: Vec<&str> = tokens.iter().map(|t| t.spelling.as_ref()).collect();
        assert!(spellings.contains(&"\"abcdef\""), "{spellings:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// C99 §5.1.1.2 phase 2 splices backslash-newline before tokenization,
    /// so a string literal continued across a physical line break must
    /// reach the parser as one logical spelling (#10650).
    #[test]
    fn backslash_newline_splices_yield_logical_string_spellings() {
        let dir = directory();
        let root = dir.join("splices.c");
        // Ordinary LF splice, CRLF splice, splice directly after the
        // opening quote (fasta.c:120 shape), escape-then-splice
        // (queens.c:210 shape), escaped quote after a splice, a spliced
        // character constant, and a splice joining two identifier halves.
        std::fs::write(&root, concat!(
            "const char *a = \"abc\\\ndef\";\n",
            "const char *b = \"abc\\\r\ndef\";\n",
            "const char *c = \"\\\nGGCC\\\nGG\";\n",
            "const char *d = \"Usage: %s [-ac] n\\n\\\n\\tn\\tNumber\\n\";\n",
            "const char *e = \"a\\\n\\\"b\";\n",
            "const char f = 'a\\\n';\n",
            "int int\\\nx;\n",
        )).unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let spellings: Vec<&str> = tokens.iter().map(|t| t.spelling.as_ref()).collect();
        for expected in [
            "\"abcdef\"",
            "\"GGCCGG\"",
            "\"Usage: %s [-ac] n\\n\\tn\\tNumber\\n\"",
            "\"a\\\"b\"",
            "'a'",
            "intx",
        ] {
            assert!(spellings.contains(&expected), "missing {expected:?} in {spellings:?}");
        }
        // No delivered spelling may retain a raw splice byte pair.
        for spelling in &spellings {
            assert!(!spelling.contains("\\\n"), "raw splice leaked: {spelling:?}");
            assert!(!spelling.contains("\\\r"), "raw CRLF splice leaked: {spelling:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backslash_newline_splices_survive_macro_boundaries() {
        let dir = directory();
        let root = dir.join("macro_splice.c");
        std::fs::write(&root, concat!(
            "#define GREETING \"hello\\\n world\"\n",
            "#define ID(x) x\n",
            "#define STR(x) #x\n",
            "const char *g = GREETING;\n",
            "const char *h = ID(\"ab\\\ncd\");\n",
            "const char *s = STR(\"a\\\nb\");\n",
            "const char *t = STR(ab\\\ncd);\n",
        )).unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let spellings: Vec<&str> = tokens.iter().map(|t| t.spelling.as_ref()).collect();
        for expected in [
            "\"hello world\"",
            "\"abcd\"",
            "\"\\\"ab\\\"\"",
        ] {
            assert!(spellings.contains(&expected), "missing {expected:?} in {spellings:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn spliced_literals_keep_physical_diagnostic_locations() {
        let dir = directory();
        let root = dir.join("locations.c");
        std::fs::write(&root, concat!(
            "int before;\n",
            "const char *s = \"x\\\ny\";\n",
            "int after;\n",
        )).unwrap();
        let tokens = start(&root, &[OsString::from("-E"), OsString::from("-nostdinc")])
            .unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        let line_of = |name: &str| tokens.iter()
            .find(|t| t.spelling.as_ref() == name).map(|t| t.line);
        // Locations stay physical: the spliced literal occupies lines 2-3,
        // so the following declaration is reported on line 4, matching GCC.
        assert_eq!(line_of("before"), Some(1));
        assert_eq!(line_of("\"xy\""), Some(2));
        assert_eq!(line_of("after"), Some(4));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
