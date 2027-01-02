//! Shared streaming CPP adapter for the syntax parser, without expanded text buffering.
use crate::internal_rcc::stream::TokenStream;
use crate::token_origins::{TokenOrigin, TokenOrigins};
use mini_c_syntax::{
    ast::Span,
    diag::{Diagnostic, DiagnosticCode, SourceWarningPolicy},
    lexer::{ParserToken, ParserTokenSource, Scanner, TokenText},
    pack::SourcePackPolicy,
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
    pack_policy: Option<Rc<RefCell<SourcePackPolicy>>>,
}

/// Lower one owned streaming PP-token spelling into parser tokens.
///
/// The common case is one scanner token covering the complete spelling
/// (identifier, keyword, literal, number, punctuation). Move the received
/// spelling Arc into that token instead of allocating a second Arc over the
/// same bytes. Multi-token spellings, leading/trailing whitespace, and any
/// scanner-synthesized spelling use the copy fallback while preserving the
/// scanner's exact token text, spans and virtual-offset errors.
fn scan_pp_spelling(
    spelling: Arc<str>,
    start: usize,
    pending: &mut VecDeque<ParserToken<'static>>,
) -> Result<(), Diagnostic> {
    let spelling_len = spelling.len();
    let virtual_end = start.saturating_add(spelling_len.saturating_add(1));
    let mut lexer = Scanner::new(&spelling);
    let mut offset_in_spelling = 0usize;
    let first = lexer.next_token(None).map_err(|mut error| {
        error.span.lo += start;
        error.span.hi += start;
        error
    })?;
    let Some(first) = first else { return Ok(()); };
    if first.span.lo < offset_in_spelling {
        return Err(Diagnostic::lexical(
            Span { lo: start, hi: virtual_end },
            "internal CPP token lexer moved backwards",
        ));
    }
    offset_in_spelling = first.span.hi;
    let first_kind = first.kind;
    let first_span = first.span;
    let reuse_whole_spelling = first_span.lo == 0
        && first_span.hi == spelling_len
        && first.text.len() == spelling_len
        && first.text.as_ptr() == spelling.as_ptr();
    if reuse_whole_spelling {
        pending.push_back(ParserToken {
            kind: first_kind,
            text: TokenText::Shared(spelling),
            span: Span {
                lo: start,
                hi: start.saturating_add(first_span.hi),
            },
        });
        return Ok(());
    }
    pending.push_back(ParserToken {
        kind: first_kind,
        text: TokenText::Shared(Arc::from(first.text)),
        span: Span {
            lo: start.saturating_add(first_span.lo),
            hi: start.saturating_add(first_span.hi),
        },
    });
    loop {
        let token = lexer.next_token(None).map_err(|mut error| {
            error.span.lo += start;
            error.span.hi += start;
            error
        })?;
        let Some(token) = token else { break; };
        if token.span.lo < offset_in_spelling {
            return Err(Diagnostic::lexical(
                Span { lo: start, hi: virtual_end },
                "internal CPP token lexer moved backwards",
            ));
        }
        offset_in_spelling = token.span.hi;
        pending.push_back(ParserToken {
            kind: token.kind,
            text: TokenText::Shared(Arc::from(token.text)),
            span: Span {
                lo: start.saturating_add(token.span.lo),
                hi: start.saturating_add(token.span.hi),
            },
        });
    }
    Ok(())
}

impl CppTokens {
    /// Construct the adapter and share the incrementally populated origin map.
    pub fn new(stream: TokenStream, origins: Rc<RefCell<TokenOrigins>>) -> Self {
        Self { stream, pending: VecDeque::new(), offset: 0, origins, warning_policy: None, pack_policy: None }
    }
    /// Share source-local warning policy indexed by virtual parser offsets.
    pub fn with_warning_policy(mut self, policy: Rc<RefCell<SourceWarningPolicy>>) -> Self {
        self.warning_policy = Some(policy);
        self
    }
    /// Share source-local `#pragma pack` policy indexed by virtual parser offsets.
    pub fn with_pack_policy(mut self, policy: Rc<RefCell<SourcePackPolicy>>) -> Self {
        self.pack_policy = Some(policy);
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
            for event in self.stream.take_pack_events() {
                if let Some(policy) = &self.pack_policy {
                    super::apply_pack_event(&mut policy.borrow_mut(), self.offset, &event)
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
                None => return Ok(None),
            };
            let start = self.offset;
            let spelling_len = pp.spelling.len();
            // One artificial separator between expanded pp-tokens prevents
            // lexing 'a + + b' as 'a++b'. This is a virtual offset only:
            // no complete text buffer is materialized.
            self.offset = self.offset.saturating_add(spelling_len.saturating_add(1));
            self.origins.borrow_mut().push(TokenOrigin {
                output_start: start, output_end: start + spelling_len,
                source: pp.site.source.clone(), source_start: pp.site.start,
                source_end: pp.site.end, file: pp.site.file.clone(), line: pp.site.line,
                column: pp.column,
                expansion: pp.expansion.clone(),
            });
            scan_pp_spelling(pp.spelling, start, &mut self.pending)?;
            // Any CPP spelling which is whitespace/comment-only is skipped.
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use mini_c_syntax::lexer::TokenKind;

    fn shared_text<'a>(token: &'a ParserToken<'static>) -> &'a Arc<str> {
        match &token.text {
            TokenText::Shared(text) => text,
            TokenText::Borrowed(_) => panic!("streaming parser tokens must own Arc text"),
        }
    }

    #[test]
    fn full_span_single_tokens_move_the_received_arc_without_copying() {
        let long_identifier = "a".repeat(1024);
        let cases: Vec<(&str, TokenKind)> = vec![
            ("identifier", TokenKind::Identifier),
            ("for", TokenKind::Identifier),
            ("a$b", TokenKind::Identifier),
            ("12345", TokenKind::Number),
            ("1.25e+3f", TokenKind::FloatingNumber),
            ("'a'", TokenKind::Character),
            ("\"a\\\"b\"", TokenKind::String),
            ("+", TokenKind::Punctuation),
            (long_identifier.as_str(), TokenKind::Identifier),
        ];
        for (text, kind) in cases {
            let spelling: Arc<str> = Arc::from(text);
            let original = Arc::as_ptr(&spelling);
            let weak = Arc::downgrade(&spelling);
            let mut pending = VecDeque::new();
            scan_pp_spelling(spelling, 700, &mut pending).expect("single spelling lowers");
            assert_eq!(pending.len(), 1, "{text:?}");
            let token = pending.pop_front().unwrap();
            assert_eq!(token.kind, kind, "{text:?}");
            assert_eq!(token.text.as_ref(), text, "{text:?}");
            assert_eq!(token.span, Span { lo: 700, hi: 700 + text.len() }, "{text:?}");
            assert_eq!(Arc::as_ptr(shared_text(&token)), original,
                "full-span token must retain the received Arc allocation: {text:?}");
            assert_eq!(weak.strong_count(), 1,
                "fallback copy would have dropped the received allocation: {text:?}");
        }
    }

    #[test]
    fn multi_token_and_partial_span_spellings_keep_exact_fallback_shape() {
        struct ExpectedToken {
            text: &'static str,
            lo: usize,
            hi: usize,
        }
        let cases: &[(&str, &[ExpectedToken])] = &[
            ("a+b", &[
                ExpectedToken { text: "a", lo: 0, hi: 1 },
                ExpectedToken { text: "+", lo: 1, hi: 2 },
                ExpectedToken { text: "b", lo: 2, hi: 3 },
            ]),
            ("int x;", &[
                ExpectedToken { text: "int", lo: 0, hi: 3 },
                ExpectedToken { text: "x", lo: 4, hi: 5 },
                ExpectedToken { text: ";", lo: 5, hi: 6 },
            ]),
            ("  foo  ", &[ExpectedToken { text: "foo", lo: 2, hi: 5 }]),
            ("\t/* comment */ 17\n", &[ExpectedToken { text: "17", lo: 15, hi: 17 }]),
        ];
        for (spelling_text, expected) in cases {
            let spelling: Arc<str> = Arc::from(*spelling_text);
            let original = Arc::as_ptr(&spelling);
            let weak = Arc::downgrade(&spelling);
            let mut pending = VecDeque::new();
            scan_pp_spelling(spelling, 40, &mut pending).expect("fallback spelling lowers");
            assert_eq!(pending.len(), expected.len(), "{spelling_text:?}");
            for (token, expected) in pending.iter().zip(expected.iter()) {
                assert_eq!(token.text.as_ref(), expected.text, "{spelling_text:?}");
                assert_eq!(token.span, Span { lo: 40 + expected.lo, hi: 40 + expected.hi },
                    "{spelling_text:?}");
                assert_ne!(Arc::as_ptr(shared_text(token)), original,
                    "fallback must use an independent spelling allocation: {spelling_text:?}");
            }
            assert_eq!(weak.strong_count(), 0,
                "fallback spelling must release the received allocation: {spelling_text:?}");
        }

        let spelling: Arc<str> = Arc::from(" \n\t ");
        let weak = Arc::downgrade(&spelling);
        let mut pending = VecDeque::new();
        scan_pp_spelling(spelling, 0, &mut pending).expect("whitespace-only spelling skipped");
        assert!(pending.is_empty());
        assert_eq!(weak.strong_count(), 0);
    }

    #[test]
    fn streaming_scanner_errors_keep_adjusted_spans_and_pending_tokens() {
        let mut pending = VecDeque::new();
        let error = scan_pp_spelling(Arc::from("\"unterminated"), 100, &mut pending)
            .expect_err("unterminated string must fail");
        assert_eq!(error.span, Span { lo: 100, hi: 113 });
        assert!(error.message.contains("unterminated string literal"), "{error:?}");
        assert!(pending.is_empty());

        let mut pending = VecDeque::new();
        let error = scan_pp_spelling(Arc::from("a \"bad"), 50, &mut pending)
            .expect_err("second token error must retain first token");
        assert_eq!(pending.len(), 1, "first fallback token was already queued");
        assert_eq!(pending[0].text.as_ref(), "a");
        assert_eq!(pending[0].span, Span { lo: 50, hi: 51 });
        assert_eq!(error.span, Span { lo: 52, hi: 56 });
    }

    #[test]
    fn representative_identifier_stream_reuses_each_input_allocation() {
        const TOKENS: usize = 10_000;
        let mut pending = VecDeque::new();
        let mut virtual_start = 0usize;
        for index in 0..TOKENS {
            let spelling_text = format!("identifier_{index:05}");
            let spelling: Arc<str> = Arc::from(spelling_text.as_str());
            let original = Arc::as_ptr(&spelling);
            let weak = Arc::downgrade(&spelling);
            scan_pp_spelling(spelling, virtual_start, &mut pending).expect("identifier lowers");
            assert_eq!(pending.len(), 1);
            let token = pending.pop_front().unwrap();
            assert_eq!(token.text.as_ref(), spelling_text);
            assert_eq!(token.span, Span {
                lo: virtual_start,
                hi: virtual_start + spelling_text.len(),
            });
            assert_eq!(Arc::as_ptr(shared_text(&token)), original);
            assert_eq!(weak.strong_count(), 1);
            virtual_start += spelling_text.len() + 1;
        }
    }
}
