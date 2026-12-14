//! Shared streaming CPP adapter for the syntax parser, without expanded text buffering.
use crate::internal_rcc::stream::{SourceDependency, TokenStream};
use crate::token_origins::{TokenOrigin, TokenOrigins};
use mini_c_syntax::{
    ast::Span,
    diag::{Diagnostic, DiagnosticCode, SourceWarningPolicy},
    lexer::{ParserToken, ParserTokenSource, Scanner, TokenText},
    scopes::Scopes,
};
use std::{cell::RefCell, collections::VecDeque, rc::Rc, sync::Arc};

/// Adapt expanded preprocessing tokens to the shared syntax parser.
pub struct CppTokens {
    stream: TokenStream,
    pending: VecDeque<ParserToken<'static>>,
    offset: usize,
    origins: Rc<RefCell<TokenOrigins>>,
    warning_policy: Option<Rc<RefCell<SourceWarningPolicy>>>,
    dependencies: Option<Rc<RefCell<Option<Vec<SourceDependency>>>>>,
}

impl CppTokens {
    /// Construct the adapter and share the incrementally populated origin map.
    pub fn new(stream: TokenStream, origins: Rc<RefCell<TokenOrigins>>) -> Self {
        Self { stream, pending: VecDeque::new(), offset: 0, origins, warning_policy: None, dependencies: None }
    }
    /// Publish physical include dependencies only when the parser reaches successful EOF.
    /// Construct the stream with start_with_dependencies when using this sink.
    pub fn with_dependencies(mut self, sink: Rc<RefCell<Option<Vec<SourceDependency>>>>) -> Self {
        self.dependencies = Some(sink);
        self
    }
    /// Share source-local warning policy indexed by virtual parser offsets.
    pub fn with_warning_policy(mut self, policy: Rc<RefCell<SourceWarningPolicy>>) -> Self {
        self.warning_policy = Some(policy);
        self
    }
}

impl ParserTokenSource<'static> for CppTokens {
    fn next_parser_token(
        &mut self, _scopes: Option<&Scopes>,
    ) -> Result<Option<ParserToken<'static>>, Diagnostic> {
        loop {
            if let Some(token) = self.pending.pop_front() {
                return Ok(Some(token));
            }
            let next = self.stream.next();
            for event in self.stream.take_diagnostic_events() {
                if let Some(policy) = &self.warning_policy {
                    super::apply_diagnostic_event(&mut policy.borrow_mut(), self.offset, &event)
                        .map_err(|message| Diagnostic::lexical(
                            Span { lo: self.offset, hi: self.offset }, message))?;
                }
            }
            let pp = match next {
                Some(Ok(token)) => token,
                Some(Err(message)) => {
                    return Err(Diagnostic::coded(
                        Span { lo: self.offset, hi: self.offset },
                        DiagnosticCode::Lexical,
                        format!("internal CPP: {message}"),
                    ));
                }
                None => {
                    if let Some(sink) = &self.dependencies {
                        if let Some(dependencies) = self.stream.take_dependencies() {
                            *sink.borrow_mut() = Some(dependencies);
                        }
                    }
                    return Ok(None);
                },
            };
            let start = self.offset;
            // One artificial separator between expanded pp-tokens prevents
            // lexing 'a + + b' as 'a++b'. This is a virtual offset only:
            // no complete text buffer is materialized.
            self.offset = self.offset.saturating_add(pp.spelling.len().saturating_add(1));
            self.origins.borrow_mut().push(TokenOrigin {
                output_start: start, output_end: start + pp.spelling.len(),
                source: pp.site.source.clone(), source_start: pp.site.start,
                source_end: pp.site.end, file: pp.site.file.clone(), line: pp.site.line,
                column: pp.column,
                expansion: pp.expansion.clone(),
            });
            let mut lexer = Scanner::new(&pp.spelling);
            let mut offset_in_spelling = 0usize;
            loop {
                let token = lexer.next_token(None).map_err(|mut error| {
                    error.span.lo += start;
                    error.span.hi += start;
                    error
                })?;
                let Some(token) = token else { break; };
                if token.span.lo < offset_in_spelling {
                    return Err(Diagnostic::lexical(
                        Span { lo: start, hi: self.offset },
                        "internal CPP token lexer moved backwards",
                    ));
                }
                offset_in_spelling = token.span.hi;
                let begin = start.saturating_add(token.span.lo);
                let end = start.saturating_add(token.span.hi);
                self.pending.push_back(ParserToken {
                    kind: token.kind,
                    text: TokenText::Shared(Arc::from(token.text)),
                    span: Span { lo: begin, hi: end },
                });
            }
            // Any CPP spelling which is whitespace/comment-only is skipped.
        }
    }
}

