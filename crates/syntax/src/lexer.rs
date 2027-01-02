//! A small, dependency-free token scanner for the C subset.
//! It reports byte spans and rejects invalid characters rather than skipping them.
use crate::ast::Span;
use crate::diag::Diagnostic;
use crate::scopes::Scopes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Identifier,
    TypedefName,
    Number,
    FloatingNumber,
    Character,
    String,
    Punctuation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: TokenKind,
    pub text: &'a str,
    pub span: Span,
}

/// The spelling of a parser token. Borrowed tokens remain zero-copy for the
/// legacy `Scanner<&str>` path; tokens produced incrementally by a CPP
/// adapter may own an Arc-backed spelling with no source-file lifetime.
///
/// The parser only retains its current and next token, so owned spellings
/// are released as soon as parsing no longer references them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenText<'a> {
    Borrowed(&'a str),
    Shared(std::sync::Arc<str>),
}

impl AsRef<str> for TokenText<'_> {
    fn as_ref(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Shared(s) => s,
        }
    }
}

impl std::ops::Deref for TokenText<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_ref()
    }
}

/// Parser-local token which can carry either a borrowed or owned spelling.
/// It is cheap to clone: shared spellings use Arc and borrowed ones copy a
/// pointer. No token spelling is leaked to obtain a false 'static lifetime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParserToken<'a> {
    pub kind: TokenKind,
    pub text: TokenText<'a>,
    pub span: Span,
}

impl<'a> From<Token<'a>> for ParserToken<'a> {
    fn from(token: Token<'a>) -> Self {
        Self {
            kind: token.kind,
            text: TokenText::Borrowed(token.text),
            span: token.span,
        }
    }
}

/// A streaming token source that can transfer independently owned token
/// spellings. A CPP producer can implement this without preserving its
/// entire output as a String or leaking token text.
///
/// The parser performs typedef classification at each pull (and again on
/// cached lookahead), so this source may return ordinary Identifier tokens.
pub trait ParserTokenSource<'a> {
    fn next_parser_token(&mut self, scopes: Option<&Scopes>)
        -> Result<Option<ParserToken<'a>>, Diagnostic>;
}

/// Wrap the prior borrowed TokenSource implementation in the new parser
/// interface without copying source text.
pub struct BorrowedParserTokenSource<S>(pub S);

impl<'a, S: TokenSource<'a>> ParserTokenSource<'a> for BorrowedParserTokenSource<S> {
    fn next_parser_token(&mut self, scopes: Option<&Scopes>)
        -> Result<Option<ParserToken<'a>>, Diagnostic>
    {
        Ok(self.0.next_token(scopes)?.map(ParserToken::from))
    }
}


/// A pull-based lexical token provider for the declaration-at-a-time parser.
///
/// The returned token text must outlive the parser. Source slices, stable
/// macro-definition storage, or an arena owned by the caller can provide that
/// lifetime; the parser itself does not cache an expanded translation unit.
/// Implementations must never classify all typedef names in advance: callers
/// supply the **current** scope on every pull, and even cached parser
/// lookahead is reclassified after declarations update that scope.
pub trait TokenSource<'a> {
    fn next_token(&mut self, scopes: Option<&Scopes>) -> Result<Option<Token<'a>>, Diagnostic>;
}

/// Adapt a borrowed-token iterator to the parser's demand-driven interface.
///
/// This adapter keeps only the underlying iterator's own state; it does not
/// collect a Vec of tokens. Tokens from a preprocessing producer may be used
/// once their spelling storage is stable for the parser lifetime.
pub struct PullTokenSource<I> {
    tokens: I,
}

impl<I> PullTokenSource<I> {
    pub fn new(tokens: I) -> Self {
        Self { tokens }
    }
}

impl<'a, I> TokenSource<'a> for PullTokenSource<I>
where
    I: Iterator<Item = Result<Token<'a>, Diagnostic>>,
{
    fn next_token(&mut self, scopes: Option<&Scopes>) -> Result<Option<Token<'a>>, Diagnostic> {
        let mut token = match self.tokens.next() {
            Some(result) => result?,
            None => return Ok(None),
        };
        if matches!(token.kind, TokenKind::Identifier | TokenKind::TypedefName) {
            token.kind = if scopes.is_some_and(|scope| scope.is_typedef(token.text)) {
                TokenKind::TypedefName
            } else {
                TokenKind::Identifier
            };
        }
        Ok(Some(token))
    }
}

pub fn scan(source: &str) -> Result<Vec<Token<'_>>, Diagnostic> {
    Scanner::new(source).collect()
}

/// Classifies identifiers against the caller's current ordinary-identifier scope.
/// Re-scan after scope changes; parsing must not preclassify an entire translation unit.
pub fn scan_with_scopes<'a>(
    source: &'a str,
    scopes: Option<&Scopes>,
) -> Result<Vec<Token<'a>>, Diagnostic> {
    let mut scanner = Scanner::new(source);
    let mut tokens = Vec::new();
    while let Some(token) = scanner.next_token(scopes)? {
        tokens.push(token);
    }
    Ok(tokens)
}

#[cfg(test)]
thread_local! {
    static DIRECTIVE_WALK_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DIRECTIVE_WALK_TOKENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static DIRECTIVE_WALK_CALLBACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_directive_walk_stats() {
    DIRECTIVE_WALK_PASSES.with(|count| count.set(0));
    DIRECTIVE_WALK_TOKENS.with(|count| count.set(0));
    DIRECTIVE_WALK_CALLBACKS.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn directive_walk_stats() -> (usize, usize, usize) {
    (
        DIRECTIVE_WALK_PASSES.with(std::cell::Cell::get),
        DIRECTIVE_WALK_TOKENS.with(std::cell::Cell::get),
        DIRECTIVE_WALK_CALLBACKS.with(std::cell::Cell::get),
    )
}

/// Run one tokenizer pass over preprocessed/raw source, reporting directive
/// end offsets and their exact line text. Callers share this pass when both
/// warning and pack policies are needed.
pub(crate) fn visit_preprocessed_directives(
    source: &str,
    mut visit: impl FnMut(usize, &str),
) {
    #[cfg(test)]
    DIRECTIVE_WALK_PASSES.with(|count| count.set(count.get() + 1));
    #[cfg(test)]
    let mut walked_tokens = 0usize;
    #[cfg(test)]
    let mut callbacks = 0usize;
    let mut scanner = Scanner::new(source);
    while let Ok(Some(_)) = scanner.next_token_with_directives(None, |offset, line| {
        #[cfg(test)]
        {
            callbacks += 1;
        }
        visit(offset, line);
    }) {
        #[cfg(test)]
        {
            walked_tokens += 1;
        }
    }
    #[cfg(test)]
    {
        DIRECTIVE_WALK_TOKENS.with(|count| count.set(count.get() + walked_tokens));
        DIRECTIVE_WALK_CALLBACKS.with(|count| count.set(count.get() + callbacks));
    }
}

/// Incremental scanner: the parser can change the scope between calls to next_token.
/// This avoids classifying future typedef names before declarations take effect.
#[derive(Clone)]
pub struct Scanner<'a> {
    source: &'a str,
    offset: usize,
    /// True after a non-whitespace token on the current logical line.
    /// Comments are replaced by whitespace in phase 3 and do not split a line.
    line_has_token: bool,
}

impl<'a> Scanner<'a> {
    pub fn new(source: &'a str) -> Self {
        Self { source, offset: 0, line_has_token: false }
    }
    pub fn next_token(&mut self, scopes: Option<&Scopes>) -> Result<Option<Token<'a>>, Diagnostic> {
        self.next_token_with_directives(scopes, |_, _| {})
    }

    /// Observe skipped preprocessor directive lines using the same lexical
    /// rules as the parser (including comment and literal handling).
    pub fn next_token_with_directives(
        &mut self, scopes: Option<&Scopes>, mut directive: impl FnMut(usize, &str),
    ) -> Result<Option<Token<'a>>, Diagnostic> {
        let source = self.source;
        let mut offset = self.offset;
        while offset < source.len() {
            let rest = &source[offset..];
            let ch = rest.chars().next().expect("nonempty remainder");
            if ch.is_ascii_whitespace() {
                if matches!(ch, '\n' | '\r') {
                    self.line_has_token = false;
                }
                offset += ch.len_utf8();
                continue;
            }
            if ch == '#' && !self.line_has_token {
                let len = rest.find('\n').unwrap_or(rest.len());
                directive(offset + len, &rest[..len]);
                offset += len;
                continue;
            }
            if rest.starts_with("//") {
                offset += rest.find('\n').unwrap_or(rest.len());
                continue;
            }
            if let Some(body) = rest.strip_prefix("/*") {
                // The terminator must start after both opener bytes, so the
                // `*` of `/*/` cannot pair with the opener's `/`.
                match body.find("*/") {
                    Some(end) => {
                        offset += 2 + end + 2;
                        continue;
                    }
                    None => {
                        self.offset = source.len();
                        return Err(Diagnostic::coded(
                            Span {
                                lo: offset,
                                hi: source.len(),
                            },
                            crate::diag::DiagnosticCode::LexicalUnterminatedComment,
                            "unterminated block comment",
                        ));
                    }
                }
            }
            let start = offset;
            self.line_has_token = true;
            let kind = if ch.is_ascii_alphabetic() || matches!(ch, '_' | '$') {
                offset += 1;
                while offset < source.len()
                    && (source.as_bytes()[offset].is_ascii_alphanumeric()
                        // GNU C permits '$' in identifiers, including mrustc hash suffixes.
                        || matches!(source.as_bytes()[offset], b'_' | b'$'))
                {
                    offset += 1;
                }
                if scopes.is_some_and(|scope| scope.is_typedef(&source[start..offset])) {
                    TokenKind::TypedefName
                } else {
                    TokenKind::Identifier
                }
            } else if ch == '\'' {
                // Keep the original spelling and byte span. The shared
                // decoder enforces one ASCII execution character (including
                // C escapes), instead of a benchmark-specific rewrite.
                offset += 1;
                let mut closed=false;
                while offset<source.len() {
                    let b=source.as_bytes()[offset];
                    if b==b'\n' || b==b'\r' {break}
                    if b==b'\\' {
                        offset+=1;
                        if offset<source.len() && !matches!(source.as_bytes()[offset],b'\n'|b'\r'){
                            offset+=1;
                        }
                    } else if b==b'\'' {
                        offset+=1;
                        closed=true;
                        break;
                    } else {
                        offset+=1;
                    }
                }
                let literal=&source[start..offset];
                if !closed {
                    self.offset=offset;
                    return Err(Diagnostic::coded(
                        Span {lo:start,hi:offset},
                        crate::diag::DiagnosticCode::LexicalInvalidCharacter,
                        "unterminated character constant",
                    ));
                }
                if let Err(message)=crate::char_literal::parse_ascii_character(literal) {
                    self.offset=offset;
                    return Err(Diagnostic::coded(
                        Span {lo:start,hi:offset},
                        crate::diag::DiagnosticCode::LexicalInvalidCharacter,
                        message,
                    ));
                }
                TokenKind::Character
            } else if ch == '"' {
                // Preserve the spelling for the parser's later escape decoding.
                // A backslash shields the following byte from ending the token.
                offset += 1;
                let mut closed = false;
                while offset < source.len() {
                    match source.as_bytes()[offset] {
                        b'\n' | b'\r' => break,
                        b'\\' => {
                            offset += 1;
                            if offset < source.len()
                                && !matches!(source.as_bytes()[offset], b'\n' | b'\r')
                            {
                                offset += 1;
                            }
                        }
                        b'"' => {
                            offset += 1;
                            closed = true;
                            break;
                        }
                        _ => offset += 1,
                    }
                }
                if !closed {
                    self.offset = offset;
                    return Err(Diagnostic::coded(
                        Span { lo: start, hi: offset },
                        crate::diag::DiagnosticCode::LexicalInvalidCharacter,
                        "unterminated string literal",
                    ));
                }
                TokenKind::String
            } else if ch.is_ascii_digit()
                || (ch == '.' && source.as_bytes().get(offset + 1)
                    .is_some_and(u8::is_ascii_digit))
            {
                // Maximal C preprocessing-number scan: keep a decimal point,
                // exponent sign and suffix in the same token. In particular
                // 0.5f and 1e+12 must not become integer + punctuation.
                // Malformed pp-numbers are rejected as a whole, not split.
                offset += 1;
                while offset < source.len() {
                    let byte = source.as_bytes()[offset];
                    let exponent_sign = matches!(byte, b'+' | b'-')
                        && matches!(source.as_bytes()[offset - 1], b'e' | b'E' | b'p' | b'P');
                    if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.'
                        || exponent_sign
                    {
                        offset += 1;
                    } else {
                        break;
                    }
                }
                let literal = &source[start..offset];
                if matches!(literal, "0x" | "0X") {
                    self.offset = offset;
                    return Err(Diagnostic::coded(
                        Span { lo: start, hi: offset },
                        crate::diag::DiagnosticCode::LexicalNumericSuffix,
                        "hexadecimal integer constant requires at least one digit",
                    ));
                }
                if literal.bytes().all(|c| c.is_ascii_digit())
                    || crate::integer_literal::decode_integer_literal(literal).is_ok()
                {
                    // Preserve the parser's precise invalid-octal diagnostic
                    // for digit-only tokens like 08 instead of a suffix error.
                    TokenKind::Number
                } else if crate::floating_literal::floating_rank(literal).is_ok() {
                    TokenKind::FloatingNumber
                } else {
                    self.offset = offset;
                    return Err(Diagnostic::coded(
                        Span { lo: start, hi: offset },
                        crate::diag::DiagnosticCode::LexicalNumericSuffix,
                        "unsupported numeric literal or suffix",
                    ));
                }
            } else {
                let op = [
                    "<<=", ">>=", "...", "==", "!=", "<=", ">=", "&&", "||", "++", "--", "->",
                    "+=", "-=", "*=", "/=", "%=", "<<", ">>", "&=", "|=", "^=",
                ]
                .iter()
                .find(|&&op| rest.starts_with(op))
                .copied();
                if let Some(op) = op {
                    offset += op.len();
                } else if "{}()[];,?:~!+-*/%<>=&|^.#".contains(ch) {
                    offset += 1;
                } else {
                    self.offset = start + ch.len_utf8();
                    return Err(Diagnostic::coded(
                        Span {
                            lo: start,
                            hi: self.offset,
                        },
                        crate::diag::DiagnosticCode::LexicalInvalidCharacter,
                        "invalid character",
                    ));
                }
                TokenKind::Punctuation
            };
            self.offset = offset;
            return Ok(Some(Token {
                kind,
                text: &source[start..offset],
                span: Span {
                    lo: start,
                    hi: offset,
                },
            }));
        }
        self.offset = offset;
        Ok(None)
    }

    pub fn collect(mut self) -> Result<Vec<Token<'a>>, Diagnostic> {
        let mut tokens = Vec::new();
        while let Some(token) = self.next_token(None)? {
            tokens.push(token);
        }
        Ok(tokens)
    }
}


impl<'a> TokenSource<'a> for Scanner<'a> {
    fn next_token(&mut self, scopes: Option<&Scopes>) -> Result<Option<Token<'a>>, Diagnostic> {
        Scanner::next_token(self, scopes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tokens_and_comments() {
        let tokens = scan("int x /*comment*/ = 42; // tail\n x+=2;").unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.text).collect::<Vec<_>>(),
            ["int", "x", "=", "42", ";", "x", "+=", "2", ";"]
        );
    }
    #[test]
    fn ignores_preprocessor_line_markers() {
        let tokens = scan("# 1 \"header.h\" 1\nint value;\n#line 9 \"main.c\"\nint next;").unwrap();
        assert_eq!(tokens.iter().map(|t| t.text).collect::<Vec<_>>(), ["int", "value", ";", "int", "next", ";"]);
    }
    #[test]
    fn gnu_dollar_identifier_suffix_is_not_split() {
        let source = "int mangled$123abc; mangled$123abc += 1;";
        let tokens = scan(source).unwrap();
        let identifiers: Vec<_> = tokens.iter()
            .filter(|token| token.kind == TokenKind::Identifier)
            .map(|token| token.text).collect();
        assert_eq!(identifiers, ["int", "mangled$123abc", "mangled$123abc"]);
        assert_eq!(tokens[1].span, Span { lo: 4, hi: 18 });
        let mut scopes = Scopes::new();
        scopes.declare("type$abcd", crate::scopes::Binding::Typedef);
        assert_eq!(scan_with_scopes("type$abcd x;", Some(&scopes)).unwrap()[0].kind,
            TokenKind::TypedefName);
    }
    #[test]
    fn gnu_dollar_identifier_start_is_not_split() {
        let tokens = scan("int $a; int $; $a = $;").unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.text).collect::<Vec<_>>(),
            ["int", "$a", ";", "int", "$", ";", "$a", "=", "$", ";"]
        );
        assert_eq!(tokens[1].span, Span { lo: 4, hi: 6 });
    }
    #[test]
    fn invalid_utf8_character_span() {
        let error = scan("int β;").unwrap_err();
        assert_eq!(error.span, Span { lo: 4, hi: 6 });
    }
    #[test]
    fn typedef_shadowing_classification() {
        use crate::scopes::Binding;
        let mut scopes = Scopes::new();
        scopes.declare("T", Binding::Typedef);
        assert_eq!(
            scan_with_scopes("T x;", Some(&scopes)).unwrap()[0].kind,
            TokenKind::TypedefName
        );
        scopes.enter();
        scopes.declare("T", Binding::Ordinary);
        assert_eq!(
            scan_with_scopes("T x;", Some(&scopes)).unwrap()[0].kind,
            TokenKind::Identifier
        );
    }
    #[test]
    fn incremental_typedef_scope_changes() {
        use crate::scopes::Binding;
        let mut scopes = Scopes::new();
        let mut scanner = Scanner::new("T T T");
        assert_eq!(
            scanner.next_token(Some(&scopes)).unwrap().unwrap().kind,
            TokenKind::Identifier
        );
        scopes.declare("T", Binding::Typedef);
        assert_eq!(
            scanner.next_token(Some(&scopes)).unwrap().unwrap().kind,
            TokenKind::TypedefName
        );
        scopes.enter();
        scopes.declare("T", Binding::Ordinary);
        assert_eq!(
            scanner.next_token(Some(&scopes)).unwrap().unwrap().kind,
            TokenKind::Identifier
        );
        assert!(scanner.next_token(Some(&scopes)).unwrap().is_none());
    }
    #[test]
    fn c_character_tokens_have_original_spans() {
        let tokens=scan("x='a'; y='\\n'; z='\\'';").unwrap();
        let literals:Vec<_>=tokens.into_iter().filter(|t|t.kind==TokenKind::Character).collect();
        assert_eq!(literals.iter().map(|t|t.text).collect::<Vec<_>>(),
            ["'a'",r"'\n'",r"'\''"]);
        assert_eq!(literals[0].span,Span {lo:2,hi:5});
        for text in ["''","'ab'",r"'\x'",r"'\q'","'unterminated"]{
            assert!(scan(text).is_err(),"{text}");
        }
    }
    #[test]
    fn unsupported_suffix_rejected() {
        assert!(scan("123abc").is_err());
    }
    #[test]
    fn unterminated_comment() {
        assert!(scan("x /* oops")
            .unwrap_err()
            .message
            .contains("unterminated"));
    }
    #[test]
    fn comment_terminator_cannot_overlap_opener() {
        let source = "int before; /*/ not C at all; */ /**/ int actual;";
        let tokens = scan(source).unwrap();
        assert_eq!(
            tokens.iter().map(|t| t.text).collect::<Vec<_>>(),
            ["int", "before", ";", "int", "actual", ";"]
        );
        let int_lo = source.find("int actual").unwrap();
        assert_eq!(tokens[3].span, Span { lo: int_lo, hi: int_lo + 3 });
        assert_eq!(tokens[4].span, Span { lo: int_lo + 4, hi: int_lo + 10 });

        let unterminated = "int before; /*/ int actual;";
        let error = scan(unterminated).unwrap_err();
        assert_eq!(
            error.code,
            crate::diag::DiagnosticCode::LexicalUnterminatedComment
        );
        assert_eq!(
            error.span,
            Span { lo: 12, hi: unterminated.len() }
        );
    }
    #[test]
    fn string_tokens_preserve_escapes_and_spans() {
        let tokens = scan(r#"char *p="a\"b";"#).unwrap();
        let literal = tokens.iter().find(|t| t.kind == TokenKind::String).unwrap();
        assert_eq!(literal.text, r#""a\"b""#);
        assert_eq!(literal.span, Span { lo: 8, hi: 14 });
        for bad in ["\"unfinished", "\"line\nbreak\"", "\"trailing\\"] {
            assert!(scan(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hexadecimal_and_octal_token_spans() {
        let tokens = scan("x=0x7f; y=0X2A; z=077;").unwrap();
        let numbers: Vec<_> = tokens.iter().filter(|t| t.kind == TokenKind::Number).collect();
        assert_eq!(numbers.iter().map(|t| t.text).collect::<Vec<_>>(),
            ["0x7f", "0X2A", "077"]);
        assert_eq!(numbers[0].span, Span { lo: 2, hi: 6 });
        let suffixes = scan("x=12U; y=0x80000000Lu; z=077UL;").unwrap();
        assert_eq!(suffixes.iter().filter(|t| t.kind == TokenKind::Number)
            .map(|t| t.text).collect::<Vec<_>>(),
            ["12U", "0x80000000Lu", "077UL"]);
        for bad in ["0x", "0X", "0xG", "0x1g", "123abc", "123lll", "123lul", "0b101"] {
            assert!(scan(bad).is_err(), "{bad}");
        }
    }


    #[test]
    fn directives_after_leading_comments_preserve_offsets_and_spans() {
        let source = concat!(
            "  /* same-line */ #pragma pack(push,1)\n",
            "struct A { char c; int i; };\n",
            "/* multi\n",
            "   line */ #pragma pack(pop)\n",
            "// line comment\n",
            "#pragma GCC diagnostic push\n",
            "int tail;\n",
        );
        let mut scanner = Scanner::new(source);
        let mut directives = Vec::new();
        let mut tokens = Vec::new();
        while let Some(token) = scanner.next_token_with_directives(None,
            |offset, line| directives.push((offset, line.to_owned()))).unwrap()
        {
            tokens.push((token.text.to_owned(), token.span));
        }
        let expected = [
            "#pragma pack(push,1)", "#pragma pack(pop)", "#pragma GCC diagnostic push",
        ];
        assert_eq!(directives.len(), expected.len());
        for (directive, line) in directives.iter().zip(expected) {
            let start = source.find(line).unwrap();
            assert_eq!(directive.0, start + line.len(), "{line}");
            assert_eq!(directive.1, line);
        }
        assert_eq!(tokens.iter().map(|(text, _)| text.as_str()).collect::<Vec<_>>(),
            ["struct", "A", "{", "char", "c", ";", "int", "i", ";", "}", ";",
             "int", "tail", ";"]);
        let struct_lo = source.find("struct A").unwrap();
        assert_eq!(tokens[0].1, Span { lo: struct_lo, hi: struct_lo + 6 });
        let tail_lo = source.find("int tail").unwrap();
        assert_eq!(tokens[11].1, Span { lo: tail_lo, hi: tail_lo + 3 });
    }

    #[test]
    fn directives_require_no_preceding_token_on_logical_line() {
        let source = concat!(
            "int before; /* intervening */ #pragma pack(1)\n",
            "int middle; /* multi\n",
            "line */ #pragma pack(2)\n",
            "int after;\n",
        );
        let mut scanner = Scanner::new(source);
        let mut directives = Vec::new();
        let mut tokens = Vec::new();
        while let Some(token) = scanner.next_token_with_directives(None,
            |offset, line| directives.push((offset, line.to_owned()))).unwrap()
        {
            tokens.push(token.text.to_owned());
        }
        assert!(directives.is_empty(), "{directives:?}");
        assert_eq!(tokens.iter().filter(|text| text.as_str() == "#").count(), 2);

        let source = "int before; /* multi\nline */\n#pragma pack(1)\nint after;\n";
        let mut scanner = Scanner::new(source);
        let mut directives = Vec::new();
        while scanner.next_token_with_directives(None,
            |offset, line| directives.push((offset, line.to_owned()))).unwrap().is_some() {}
        assert_eq!(directives, vec![(
            source.find("#pragma pack(1)").unwrap() + "#pragma pack(1)".len(),
            "#pragma pack(1)".to_owned()
        )]);
    }

    #[test]
    fn m10_decimal_floats_are_single_pp_number_tokens_with_exact_spans() {
        let src = "a=0.5f; b=1e+12; c=.25L; d=0x1f; e=0x1.0p-100f;";
        let tokens = scan(src).unwrap();
        let float_tokens: Vec<_> = tokens.iter()
            .filter(|t| t.kind == TokenKind::FloatingNumber).collect();
        assert_eq!(float_tokens.iter().map(|t| t.text).collect::<Vec<_>>(),
            ["0.5f", "1e+12", ".25L", "0x1.0p-100f"]);
        assert_eq!(float_tokens[0].span, Span { lo: 2, hi: 6 });
        assert_eq!(float_tokens[1].span, Span { lo: 10, hi: 15 });
        assert_eq!(float_tokens[2].span, Span { lo: 19, hi: 23 });
        assert_eq!(tokens.iter().filter(|t| t.kind == TokenKind::Number)
            .map(|t| t.text).collect::<Vec<_>>(), ["0x1f"]);
        for invalid in ["1e+", "1.2.3", "0.5ff", "1e+_2", "0x1p+"] {
            let error = scan(invalid).expect_err("must reject malformed pp-number");
            assert_eq!(error.code, crate::diag::DiagnosticCode::LexicalNumericSuffix);
            assert_eq!(error.span, Span { lo: 0, hi: invalid.len() });
        }
    }

}
