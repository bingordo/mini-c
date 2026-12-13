//! Incremental parser adapter for explicitly preprocessed input. Line markers
//! are observed by the same scanner that supplies syntax tokens.
use crate::{source_map::parse_marker, token_origins::{TokenOrigin, TokenOrigins}};
use mini_c_syntax::{diag::{Diagnostic, SourceWarningPolicy}, lexer::{Scanner, Token, TokenSource}, scopes::Scopes};
use std::{cell::RefCell, rc::Rc, sync::Arc};

/// Borrow already-preprocessed text and retain shared diagnostic excerpts.
pub struct PreprocessedTokens<'a> {
    scanner: Scanner<'a>,
    source: &'a str,
    excerpt: Arc<str>,
    file: Arc<str>,
    line: usize,
    cursor: usize,
    origins: Rc<RefCell<TokenOrigins>>,
    warning_policy: Option<Rc<RefCell<SourceWarningPolicy>>>,
}

impl<'a> PreprocessedTokens<'a> {
    pub fn new(source: &'a Arc<str>, file: &str, origins: Rc<RefCell<TokenOrigins>>) -> Self {
        Self { scanner: Scanner::new(source), source, excerpt: source.clone(),
            file: file.into(), line: 1, cursor: 0, origins, warning_policy: None }
    }

    /// Record diagnostic pragma events at their original byte offsets.
    pub fn with_warning_policy(mut self, policy: Rc<RefCell<SourceWarningPolicy>>) -> Self {
        self.warning_policy = Some(policy);
        self
    }
}

impl<'a> TokenSource<'a> for PreprocessedTokens<'a> {
    fn next_token(&mut self, scopes: Option<&Scopes>) -> Result<Option<Token<'a>>, Diagnostic> {
        let source = self.source;
        let (file, line, cursor) = (&mut self.file, &mut self.line, &mut self.cursor);
        let policy = &self.warning_policy;
        let mut policy_error = None;
        let mut marker_pending = false;
        let token = self.scanner.next_token_with_directives(scopes, |end, directive| {
            if let Some((next_line, next_file)) = parse_marker(directive) {
                if let Some(next_file) = next_file { *file = next_file.into(); }
                // GCC markers denote the following line, including line zero.
                *line = next_line;
                *cursor = end;
                marker_pending = true;
            }
            if let Some(policy) = policy {
                if let Err(message) = policy.borrow_mut().apply_directive(end, directive) {
                    policy_error = Some(Diagnostic::lexical(mini_c_syntax::ast::Span { lo: end, hi: end }, message));
                }
            }
        })?;
        if let Some(error) = policy_error { return Err(error); }
        if let Some(token) = token {
            let newlines = source.as_bytes()[*cursor..token.span.lo].iter().filter(|&&b| b == b'\n').count();
            *line = line.saturating_add(newlines.saturating_sub(usize::from(marker_pending)));
            *cursor = token.span.hi;
            self.origins.borrow_mut().push(TokenOrigin {
                output_start: token.span.lo, output_end: token.span.hi,
                source: self.excerpt.clone(), source_start: token.span.lo,
                source_end: token.span.hi, file: file.clone(), line: *line,
                // Preprocessed columns are not original macro spelling columns.
                column: 0, expansion: None,
            });
            Ok(Some(token))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gcc_zero_line_marker_and_blank_lines() {
        let source: Arc<str> = "# 0 \"builtin.h\"\nint a;\n\nint b;\n".into();
        let origins = Rc::new(RefCell::new(TokenOrigins::default()));
        let mut tokens = PreprocessedTokens::new(&source, "input.i", origins.clone());
        while tokens.next_token(None).unwrap().is_some() {}
        let map = origins.borrow();
        assert_eq!(map.lookup(source.find("int a").unwrap()).unwrap().line, 0);
        assert_eq!(map.lookup(source.find("int b").unwrap()).unwrap().line, 2);
    }

    #[test]
    fn markers_are_consumed_with_tokens_not_in_a_prepass() {
        let source: Arc<str> = "# 8 \"header.h\" 1\nint a;\n#line 42 \"main.c\"\nint b;\n#line 90\nint c;\n".into();
        let origins = Rc::new(RefCell::new(TokenOrigins::default()));
        let mut tokens = PreprocessedTokens::new(&source, "input.i", origins.clone());
        assert!(origins.borrow().lookup(source.find("int a").unwrap()).is_none());
        let first = tokens.next_token(None).unwrap().unwrap();
        assert_eq!(origins.borrow().lookup(first.span.lo).unwrap().line, 8);
        assert!(origins.borrow().lookup(source.find("int b").unwrap()).is_none());
        while tokens.next_token(None).unwrap().is_some() {}
        let map = origins.borrow();
        let second = map.lookup(source.find("int b").unwrap()).unwrap();
        assert_eq!((&*second.file, second.line, second.column), ("main.c", 42, 0));
        let third = map.lookup(source.find("int c").unwrap()).unwrap();
        assert_eq!((&*third.file, third.line), ("main.c", 90));
    }
}
