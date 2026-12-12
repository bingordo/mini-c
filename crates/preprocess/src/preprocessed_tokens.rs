//! Incremental parser adapter for explicitly preprocessed input. Line markers
//! are observed by the same scanner that supplies syntax tokens.
use crate::{source_map::parse_marker, token_origins::{TokenOrigin, TokenOrigins}};
use mini_c_syntax::{diag::Diagnostic, lexer::{Scanner, Token, TokenSource}, scopes::Scopes};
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
}

impl<'a> PreprocessedTokens<'a> {
    pub fn new(source: &'a Arc<str>, file: &str, origins: Rc<RefCell<TokenOrigins>>) -> Self {
        Self { scanner: Scanner::new(source), source, excerpt: source.clone(),
            file: file.into(), line: 1, cursor: 0, origins }
    }
}

impl<'a> TokenSource<'a> for PreprocessedTokens<'a> {
    fn next_token(&mut self, scopes: Option<&Scopes>) -> Result<Option<Token<'a>>, Diagnostic> {
        let source = self.source;
        let (file, line, cursor) = (&mut self.file, &mut self.line, &mut self.cursor);
        let token = self.scanner.next_token_with_directives(scopes, |end, directive| {
            if let Some((next_line, next_file)) = parse_marker(directive) {
                *file = next_file.into();
                // Callback offset excludes the newline; the next token's
                // gap includes it. GCC markers denote the following line.
                *line = next_line.saturating_sub(1);
                *cursor = end;
            }
        })?;
        if let Some(token) = token {
            *line += source.as_bytes()[*cursor..token.span.lo].iter().filter(|&&b| b == b'\n').count();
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
    fn markers_are_consumed_with_tokens_not_in_a_prepass() {
        let source: Arc<str> = "# 8 \"header.h\" 1\nint a;\n#line 42 \"main.c\"\nint b;\n".into();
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
    }
}
