//! Incremental parser for the first supported subset of external declarations.
//! Each complete function body is returned separately; earlier bodies are not retained.
use crate::ast::{AsmOperand, BinOp, Decl, Designator, Expr, FloatRank, Function, MemberAlignment, Qualifiers, Span, StaticAssert, Stmt, StorageClass, SymbolAttributes, SymbolVisibility, TagKind, Type, UnOp};
use crate::diag::{Diagnostic, DiagnosticCode};
use crate::lexer::{BorrowedParserTokenSource, ParserToken, ParserTokenSource, Scanner, TokenKind, TokenSource};
use crate::stream::{ExternalItem, ItemSource};
use crate::scopes::{Binding, Scopes};

/// Bound recursive productions on ordinary compiler/test thread stacks.
/// A parenthesized expression enters several productions; the budget is
/// not a count of tokens or parentheses. Keep it conservative in debug builds,
/// where parser stack frames are substantially larger.
const MAX_RECURSION_DEPTH: usize = 128;
// Statement productions retain larger AST temporaries than expressions.
const STATEMENT_RECURSION_COST: usize = 4;
const PREFIX_RECURSION_COST: usize = 4;

/// Accept an unadorned GNU attribute identifier or its exactly double-
/// underscored spelling; arbitrary single/triple underscores are not aliases.
fn gnu_attribute_spelling(name: &str) -> &str {
    name.strip_prefix("__")
        .and_then(|inner| inner.strip_suffix("__"))
        .unwrap_or(name)
}

/// Whether a normalized GNU attribute spelling is a bare advisory function
/// promise that a file-scope prefix position may defer to the completed
/// declarator (bingordo/compiler#10623). Every entry takes no arguments and
/// carries no checked metadata, so deferring only decides *where* the
/// existing function-declarator requirement is diagnosed, never whether an
/// attribute is accepted. Argument-bearing attributes keep their immediate
/// fail-closed diagnostics because their operands are validated against a
/// function signature that a prefix position cannot know yet.
fn is_deferrable_prefix_function_attribute(name: &str) -> bool {
    matches!(name,
        "nothrow" | "leaf" | "pure" | "const" | "cold" | "warn_unused_result"
        | "deprecated" | "returns_nonnull" | "noclone" | "artificial")
}

/// Syntactic declarator operators, stored inside-out until the base type is known.
/// Applying them from the outside inward gives the C binding order:
/// `int *a[3]` is an array of pointers; `int (*a)[3]` is a pointer to an array.
/// This is parser-internal, so checked/frontend APIs still use `Type`.
enum Declarator {
    Name(String, Option<Span>),
    Pointer(Box<Self>, Qualifiers),
    Array(Box<Self>, Option<Expr>),
    Function(Box<Self>, Vec<Decl>, bool, bool),
}

impl Declarator {
    fn finish(self, base: Type) -> (String, Type, Option<Vec<Decl>>, Option<Span>) {
        match self {
            Self::Name(name, span) => (name, base, None, span),
            Self::Pointer(inner, qualifiers) => {
                let pointer = Type::Pointer(Box::new(base));
                inner.finish(if qualifiers.any() {
                    Type::Qualified(Box::new(pointer), qualifiers)
                } else {
                    pointer
                })
            },
            Self::Array(inner, bound) => inner.finish(Type::Array(Box::new(base), bound.map(Box::new))),
            Self::Function(inner, params, variadic, unprototyped) => {
                let param_types = params.iter().map(|param| param.ty.clone()).collect();
                let function_ty = if unprototyped {
                    Type::UnprototypedFunction { result: Box::new(base) }
                } else if variadic {
                    Type::VariadicFunction { result: Box::new(base), params: param_types }
                } else {
                    Type::Function { result: Box::new(base), params: param_types }
                };
                let (name, ty, inner_params, name_span) = inner.finish(function_ty);
                // Preserve parameters from the function declarator bound
                // closest to the declared identifier. A nested outer
                // function suffix may instead describe the function type
                // RETURNED through a pointer:
                //
                //   int (*select(int flag, int (*cb)(int)))(int);
                //
                // Here `flag` and `cb` are the definition's parameters,
                // whereas the final unnamed `(int)` describes the returned
                // function pointer. Never overwrite the inner definition
                // parameters with those of the returned function.
                let definition_params = if matches!(&ty,
                    Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. })
                {
                    inner_params.or(Some(params))
                } else {
                    inner_params
                };
                (name, ty, definition_params, name_span)
            }
        }
    }
}

/// GNU language syntax policy, independent of the target ABI and warning groups.
/// Existing embedding APIs keep their compatibility default until their callers
/// explicitly choose a language mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GnuExtensions { Disabled, Enabled }

impl GnuExtensions {
    /// Select the GNU extension policy from GCC-style standard spellings.
    /// This does not claim a complete implementation of each ISO revision.
    pub fn from_std_flag(flag:&str)->Result<Self,String> {
        match flag {
            "-std=c99"|"-std=c11"|"-std=c17"|"-std=c18" => Ok(Self::Disabled),
            "-std=gnu99"|"-std=gnu11"|"-std=gnu17"|"-std=gnu18" => Ok(Self::Enabled),
            _=>Err(format!("unsupported language mode: {flag}")),
        }
    }
}

pub struct Parser<'a> {
    scanner: Box<dyn ParserTokenSource<'a> + 'a>,
    input_len: usize,
    /// Furthest token seen so a true pull stream can diagnose truncated
    /// source without knowing the final translation-unit length up front.
    last_seen_end: usize,
    expression_spans: bool,
    gnu_extensions: GnuExtensions,
    extension_scope: bool,
    pending_file_extension: bool,
    lookahead: Option<ParserToken<'a>>,
    // Nonconsuming two-token lookahead replaces Scanner::clone, which
    // cannot work for one-shot preprocessing token iterators.
    second_lookahead: Option<Option<ParserToken<'a>>>,
    scopes: Scopes,
    brace_depth: usize,
    recursion_depth: usize,
    block_recovery_budget: usize,
    block_errors: Vec<Diagnostic>,
    pending_file_binding: Option<(String, Option<Binding>)>,
    // Incremental external comma declarators. Keep only their common base
    // and storage class; each next_item parses/delivers one declaration,
    // without retaining a translation-unit AST or all initializers.
    pending_file_group: Option<(Type, usize, StorageClass, bool, bool, SymbolAttributes, bool)>,
    /// Monotonic identity for comma-separated declaration groups whose common
    /// specifier contains an inline aggregate or enum definition.
    next_declaration_group: u64,
    /// Bare advisory function attributes parsed in a file-scope prefix
    /// position, held until the completed declarator confirms a function
    /// declaration (bingordo/compiler#10623). GCC attaches a prefix
    /// attribute list to the declaration that follows, but whether that
    /// declarator is a function is known only once it is complete, so
    /// these entries are recorded here and checked when the declaration
    /// completes, mirroring `validate_noreturn_declarator`. The entries
    /// survive a file-scope comma group so every declarator in the group
    /// is checked; a fresh declaration clears them.
    prefix_function_attributes: Vec<Span>,
}

impl<'a> Parser<'a> {
    pub fn new(source: &'a str) -> Self {
        Self::from_token_source(Scanner::new(source), source.len())
    }

    /// Parse tokens as they are requested from a producer rather than from
    /// one preprocessed source string. The caller owns the storage for
    /// borrowed token spellings until parsing finishes.
    ///
    /// `input_len` is the final byte offset for precise unexpected-EOF
    /// diagnostics. A streaming producer may use zero if it does not yet
    /// know the final size; the parser still tracks the furthest token
    /// span observed as a fallback.
    pub fn from_token_source(
        source: impl TokenSource<'a> + 'a,
        input_len: usize,
    ) -> Self {
        Self::from_parser_token_source(BorrowedParserTokenSource(source), input_len)
    }

    /// Parse from a producer of owned-or-borrowed token spellings. The
    /// preprocessor can hand over Arc-backed tokens one at a time; its
    /// output need not remain in an immutable translation-unit String.
    pub fn from_parser_token_source(
        source: impl ParserTokenSource<'a> + 'a,
        input_len: usize,
    ) -> Self {
        Self {
            scanner: Box::new(source),
            input_len,
            last_seen_end: 0,
            expression_spans: false,
            gnu_extensions: GnuExtensions::Enabled,
            extension_scope: false,
            pending_file_extension: false,
            lookahead: None,
            second_lookahead: None,
            scopes: Scopes::new(),
            brace_depth: 0,
            recursion_depth: 0,
            block_recovery_budget: 0,
            block_errors: Vec::new(),
            pending_file_binding: None,
            pending_file_group: None,
            next_declaration_group: 1,
            prefix_function_attributes: Vec::new(),
        }
    }

    /// Enables byte-accurate expression locations for semantic diagnostics.
    /// Default Parser::new() preserves the original unannotated AST.
    pub fn new_with_spans(source: &'a str) -> Self {
        Self::new(source).with_expression_spans()
    }

    /// Preserve byte-accurate expressions in the streamed token path too.
    pub fn with_expression_spans(mut self) -> Self {
        self.expression_spans = true;
        self
    }

    pub fn with_gnu_extensions(mut self, mode:GnuExtensions)->Self {
        self.gnu_extensions=mode;
        self
    }

    fn require_gnu(&self, span:Span, spelling:&str)->Result<(),Diagnostic> {
        if self.gnu_extensions==GnuExtensions::Enabled || self.extension_scope {return Ok(());}
        Err(Diagnostic::coded(span,DiagnosticCode::SyntaxInvalidDeclaration,
            format!("GNU extension '{spelling}' requires -std=gnu11 or __extension__")))
    }

    /// Enter one recursive syntax production and report a bounded diagnostic
    /// instead of exhausting the compiler stack on hostile nesting.
    fn enter_recursion(&mut self, what:&str)->Result<(),Diagnostic> {
        self.enter_recursion_weighted(what, 1)
    }

    fn enter_recursion_weighted(&mut self, what: &str, cost: usize) -> Result<(), Diagnostic> {
        if self.recursion_depth + cost > MAX_RECURSION_DEPTH {
            let span=self.peek().ok().flatten().map_or(self.eof_span(),|token|token.span);
            return Err(Diagnostic::coded(span,DiagnosticCode::SyntaxInvalidDeclaration,
                format!("{what} nesting exceeds the supported compiler recursion limit")));
        }
        self.recursion_depth += cost;
        Ok(())
    }
    fn leave_recursion(&mut self) {
        self.recursion_depth = self.recursion_depth.saturating_sub(1);
    }

    /// One source of truth for tokens which can begin a type name. Casts,
    /// sizeof, typeof, parameter lists and declaration detection must agree;
    /// duplicated keyword lists previously omitted GNU builtins.
    fn is_type_start(&self, token:&ParserToken<'_>)->bool {
        token.kind == TokenKind::TypedefName || matches!(token.text.as_ref(),
            "void" | "_Bool" | "char" | "short" | "int" | "long" | "_Float128"
            | "float" | "double" | "signed" | "unsigned" | "const" | "volatile"
            | "restrict" | "__restrict" | "__restrict__" | "_Atomic" | "struct"
            | "union" | "enum" | "__typeof" | "__typeof__" | "__builtin_va_list")
            || (token.text.as_ref() == "typeof"
                && (self.gnu_extensions == GnuExtensions::Enabled || self.extension_scope))
    }

    /// Whether `word` is reserved as a keyword in the active C dialect.
    /// The lexer leaves keyword spellings as identifier tokens, so every
    /// identifier grammar position must consult this single classifier.
    fn is_keyword(&self, word: &str) -> bool {
        matches!(word,
            "auto" | "break" | "case" | "char" | "const" | "continue" | "default"
            | "do" | "double" | "else" | "enum" | "extern" | "float" | "for"
            | "goto" | "if" | "inline" | "int" | "long" | "register" | "restrict"
            | "return" | "short" | "signed" | "sizeof" | "static" | "struct"
            | "switch" | "typedef" | "union" | "unsigned" | "void" | "volatile"
            | "while" | "_Alignas" | "_Alignof" | "_Atomic" | "_Bool" | "_Complex"
            | "_Generic" | "_Imaginary" | "_Noreturn" | "_Static_assert"
            | "_Thread_local" | "_Float128"
            | "__alignof" | "__alignof__" | "__asm" | "__asm__"
            | "__attribute" | "__attribute__" | "__auto_type" | "__bf16"
            | "__builtin_va_list" | "__complex__" | "__const" | "__const__"
            | "__extension__" | "__float128" | "__imag" | "__imag__"
            | "__inline" | "__inline__" | "__int128" | "__int128_t"
            | "__label__" | "__real" | "__real__" | "__restrict"
            | "__restrict__" | "__signed" | "__signed__" | "__thread"
            | "__typeof" | "__typeof__" | "__uint128_t" | "__volatile"
            | "__volatile__")
            || (self.gnu_extensions == GnuExtensions::Enabled
                && matches!(word, "asm" | "typeof"))
    }

    /// Accept ordinary and typedef-name identifiers while rejecting keywords.
    fn is_identifier(&self, token: &ParserToken<'_>) -> bool {
        matches!(token.kind, TokenKind::Identifier | TokenKind::TypedefName)
            && !self.is_keyword(token.text.as_ref())
    }

    /// A declaration may also begin with a storage class or GNU auto type.
    fn is_declaration_start(&self, token:&ParserToken<'_>)->bool {
        self.is_type_start(token) || matches!(token.text.as_ref(),
            "typedef" | "static" | "extern" | "register" | "__auto_type"
            | "_Static_assert" | "__attribute__" | "__attribute")
    }

    /// Return the declarator-start span when a file-scope declaration omits
    /// its type specifier under the GNU legacy dialect, which defaults the
    /// base type to `int` with a -Wimplicit-int diagnostic
    /// (bingordo/compiler#10663). Strict ISO modes keep the required
    /// specifier error unconditionally: an omitted specifier is a removed
    /// C90 feature rather than a pedantic GNU extension, so even the
    /// __extension__ prefix does not enable it there. Only a plain
    /// identifier may begin the omitted-specifier declarator: pointer or
    /// parenthesized declarators without any specifier remain unsupported
    /// and fail closed. Keyword spellings that are not type specifiers
    /// (storage and function specifiers, GNU directives) stay on the
    /// existing error path so their diagnostics are unchanged.
    fn omitted_type_specifier_start(&mut self) -> Result<Option<Span>, Diagnostic> {
        if self.gnu_extensions != GnuExtensions::Enabled {
            return Ok(None);
        }
        let Some(token) = self.peek()? else {
            return Ok(None);
        };
        if token.kind != TokenKind::Identifier || self.is_type_start(&token) {
            return Ok(None);
        }
        if self.is_keyword(token.text.as_ref()) {
            return Ok(None);
        }
        Ok(Some(token.span))
    }

    /// Restore permission on every exit, including syntax recovery.
    fn in_extension<T>(&mut self, f:impl FnOnce(&mut Self)->Result<T,Diagnostic>)->Result<T,Diagnostic> {
        let saved=self.extension_scope;
        self.extension_scope=true;
        let result=f(self);
        self.extension_scope=saved;
        result
    }

    fn located(&self, expr: Expr, span: Span) -> Expr {
        if self.expression_spans {
            Expr::Located(Box::new(expr), span)
        } else {
            expr
        }
    }

    /// Peek past the cached token without consuming it or changing typedef scopes.
    fn followed_by(&mut self, spelling: &str) -> Result<bool, Diagnostic> {
        self.peek()?;
        if self.second_lookahead.is_none() {
            self.second_lookahead = Some(self.scanner.next_parser_token(Some(&self.scopes))?);
        }
        Ok(self.second_lookahead.as_ref().and_then(Option::as_ref)
            .is_some_and(|token| token.text.as_ref() == spelling))
    }

    /// C labels use their own namespace even when spelled as typedef names.
    fn followed_by_colon(&mut self) -> Result<bool, Diagnostic> {
        self.followed_by(":")
    }

    // A missing token belongs at the actual end of input, not byte zero.
    // In particular this must handle UTF-8 source preceding a truncated item.
    fn eof_span(&self) -> Span {
        let end = self.input_len.max(self.last_seen_end);
        Span { lo: end, hi: end }
    }

    /// Skip a damaged external item after `next_item` has reported an error.
    /// This is opt-in: ordinary users of `ItemSource` remain fail-fast.
    ///
    /// Resynchronize at a top-level semicolon or a function's closing brace.
    /// A missing semicolon followed by a new type specifier may be repaired
    /// without consuming the following declaration.
    fn rollback_last_file_binding(&mut self) {
        if let Some((name, previous)) = self.pending_file_binding.take() {
            self.scopes.restore_file_binding(&name, previous);
        }
    }

    fn recover_to_next_item(&mut self, error: &Diagnostic) -> bool {
        // A malformed typedef must not poison future typedef classification.
        self.rollback_last_file_binding();
        if self.brace_depth == 0
            && error.message.starts_with("expected ';'")
            && self.peek().ok().flatten().is_some_and(|t| matches!(
                t.text.as_ref(), "int" | "_Bool" | "char" | "short" | "long" | "_Float128" | "typeof" | "__typeof" | "__typeof__" | "float" | "double" | "void" | "signed" |
                    "unsigned" | "static" | "extern" | "register" | "typedef" | "struct" | "union" | "enum"
            ) || t.kind == TokenKind::TypedefName)
        {
            return true;
        }
        loop {
            // Lexical errors advance the underlying scanner; discard stray
            // invalid characters while synchronizing to avoid cascades.
            let token = match self.take() {
                Ok(Some(token)) => token,
                Ok(None) => return false,
                Err(_) => continue,
            };
            if self.brace_depth == 0 && matches!(token.text.as_ref(), ";" | "}") {
                return true;
            }
        }
    }

    /// Deliver valid external declarations while collecting up to `max_errors`
    /// syntax/lexer errors, without retaining function ASTs.
    pub fn for_each_item_recovering<F>(
        &mut self, max_errors: usize, mut receive: F
    ) -> Vec<Diagnostic>
    where
        F: FnMut(ExternalItem),
    {
        self.for_each_item_with_diagnostics(max_errors, |item| {
            receive(item);
            Ok(())
        })
    }

    /// Streaming syntax and consumer-error recovery, bounded by `max_errors`.
    ///
    /// A failing consumer must roll back its own state (e.g., by using the
    /// semantic checker's transactional entry point). This method restores
    /// parser typedef bindings for failed consumer items.
    pub fn for_each_item_with_diagnostics<F>(
        &mut self, max_errors: usize, mut receive: F
    ) -> Vec<Diagnostic>
    where
        F: FnMut(ExternalItem) -> Result<(), Diagnostic>,
    {
        self.for_each_item_collecting(max_errors, |item, _remaining| {
            receive(item).err().into_iter().collect()
        })
    }

    /// Allow an external item to produce several diagnostics, for instance
    /// errors from independent statements in one function. The callback gets
    /// the remaining error budget and should never return more than that many
    /// diagnostics. Parser recovery and its end-of-file guarantees are shared
    /// with the simpler single-error API.
    pub fn for_each_item_collecting<F>(
        &mut self, max_errors: usize, mut receive: F
    ) -> Vec<Diagnostic>
    where
        F: FnMut(ExternalItem, usize) -> Vec<Diagnostic>,
    {
        self.for_each_item_diagnosing(max_errors, |item, remaining, damaged| {
            if damaged { (false, Vec::new()) } else {
                let errors = receive(item, remaining);
                (errors.is_empty(), errors)
            }
        })
    }

    /// Diagnostic-only consumer. A damaged item is a partial AST, never
    /// suitable for code generation. The consumer must roll back all semantic
    /// state for such an item even if checking its surviving statements succeeds.
    /// Return (accepted, diagnostics): rejection can be silent when a previous
    /// diagnostic already explains the failure. Always roll back rejected bindings.
    pub fn for_each_item_diagnosing<F>(
        &mut self, max_errors: usize, mut receive: F
    ) -> Vec<Diagnostic>
    where
        F: FnMut(ExternalItem, usize, bool) -> (bool, Vec<Diagnostic>),
    {
        let mut errors = Vec::new();
        if max_errors == 0 { return errors; }
        loop {
            let item_error_start = errors.len();
            self.block_recovery_budget = max_errors - errors.len();
            let parsed = self.next_item();
            self.block_recovery_budget = 0;
            let damaged = !self.block_errors.is_empty();
            errors.append(&mut self.block_errors);
            if damaged {
                self.rollback_last_file_binding();
                if errors.len() >= max_errors { break; }
            }
            match parsed {
                Ok(Some(item)) => {
                    let (accepted, new_errors) = receive(item, max_errors - errors.len(), damaged);
                    if !accepted || !new_errors.is_empty() {
                        self.rollback_last_file_binding();
                    }
                    if !new_errors.is_empty() {
                        errors.extend(new_errors.into_iter().take(max_errors - errors.len()));
                        errors[item_error_start..].sort_by_key(|error| error.span.lo);
                        if errors.len() >= max_errors { break; }
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let can_resume = if errors.len() + 1 < max_errors {
                        self.recover_to_next_item(&error)
                    } else {
                        false
                    };
                    errors.push(error);
                    if !can_resume { break; }
                }
            }
        }
        errors
    }

    /// Earliest virtual input offset whose origin a future item may use.
    /// Call after a successful external-item delivery, once the consumer
    /// has retained any diagnostics or other spans from the delivered item.
    /// The common prefix of a comma-separated declaration and both tokens
    /// of nonconsuming lookahead must remain available.
    pub fn origin_retention_start(&self) -> usize {
        let mut offset = self.last_seen_end;
        for token in self.lookahead.iter().chain(self.second_lookahead.iter().flatten()) {
            offset = offset.min(token.span.lo);
        }
        if let Some((_, start, ..)) = &self.pending_file_group {
            offset = offset.min(*start);
        }
        offset
    }

    fn peek(&mut self) -> Result<Option<ParserToken<'a>>, Diagnostic> {
        if self.lookahead.is_none() {
            self.lookahead = self.scanner.next_parser_token(Some(&self.scopes))?;
            if let Some(token) = self.lookahead.as_ref() {
                self.last_seen_end = self.last_seen_end.max(token.span.hi);
            }
        }
        // Scope changes can occur while a token is held in lookahead.
        if let Some(token) = self.lookahead.as_mut() {
            if matches!(token.kind, TokenKind::Identifier | TokenKind::TypedefName) {
                token.kind = if self.scopes.is_typedef(token.text.as_ref()) {
                    TokenKind::TypedefName
                } else {
                    TokenKind::Identifier
                };
            }
        }
        Ok(self.lookahead.clone())
    }

    fn take(&mut self) -> Result<Option<ParserToken<'a>>, Diagnostic> {
        self.peek()?;
        let next = self.lookahead.take();
        if let Some(after) = self.second_lookahead.take() {
            self.lookahead = after;
        }
        if let Some(ref token) = next {
            match token.text.as_ref() {
                "{" => self.brace_depth += 1,
                "}" => self.brace_depth = self.brace_depth.saturating_sub(1),
                _ => {}
            }
        }
        Ok(next)
    }

    fn expect(&mut self, expected: &str) -> Result<ParserToken<'a>, Diagnostic> {
        // Do not consume a mismatching token: the recovery API needs to see
        // structural delimiters to resume at the next external declaration.
        match self.peek()? {
            Some(token) if token.text.as_ref() == expected =>
                Ok(self.take()?.expect("matching token was peeked")),
            Some(token) => Err(Diagnostic::coded(
                token.span,
                DiagnosticCode::SyntaxExpectedToken,
                format!("expected '{expected}', found '{}'", token.text.as_ref()),
            )),
            None => Err(Diagnostic::coded(
                self.eof_span(),
                DiagnosticCode::SyntaxExpectedToken,
                format!("expected '{expected}', found end of input"),
            )),
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, Diagnostic> {
        self.enter_recursion("expression")?;
        let result = self.parse_expr_inner();
        self.leave_recursion();
        result
    }

    fn parse_expr_inner(&mut self) -> Result<Expr, Diagnostic> {
        // The comma operator has the lowest precedence and associates to
        // the left. Assignment-expression contexts (e.g. function arguments
        // and initializer elements) call parse_assign directly.
        let mut lhs = self.parse_assign()?;
        while self.peek()?.is_some_and(|token| token.text.as_ref() == ",") {
            self.take()?;
            let rhs = self.parse_assign()?;
            let span = if self.expression_spans {
                Span {
                    lo: lhs.location().expect("located comma lhs").lo,
                    hi: rhs.location().expect("located comma rhs").hi,
                }
            } else { Span::default() };
            lhs = self.located(Expr::Comma(Box::new(lhs), Box::new(rhs)), span);
        }
        Ok(lhs)
    }

    fn parse_conditional(&mut self) -> Result<Expr, Diagnostic> {
        self.enter_recursion("expression")?;
        let result = self.parse_conditional_inner();
        self.leave_recursion();
        result
    }

    #[inline(never)]
    fn parse_conditional_inner(&mut self) -> Result<Expr, Diagnostic> {
        let mut pending = Vec::new();
        let mut condition = self.parse_binary(0)?;
        while self.peek()?.is_some_and(|token| token.text.as_ref() == "?") {
            if self.recursion_depth + pending.len() >= MAX_RECURSION_DEPTH {
                return Err(Diagnostic::coded(self.peek()?.expect("peeked conditional").span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "expression nesting exceeds the supported compiler recursion limit"));
            }
            self.take()?;
            // The middle operand is a full expression; only the false-arm
            // chain is flattened. Preserve the right-associative grammar.
            let when_true = self.parse_expr()?;
            self.expect(":")?;
            pending.push((condition, when_true));
            condition = self.parse_binary(0)?;
        }
        while let Some((test, when_true)) = pending.pop() {
            let span = if self.expression_spans {
                Span { lo: test.location().expect("located conditional condition").lo,
                    hi: condition.location().expect("located conditional false arm").hi }
            } else { Span::default() };
            condition = self.located(Expr::Conditional(
                Box::new(test), Box::new(when_true), Box::new(condition)), span);
        }
        Ok(condition)
    }

    fn parse_assign(&mut self) -> Result<Expr, Diagnostic> {
        self.enter_recursion("expression")?;
        let result = self.parse_assign_inner();
        self.leave_recursion();
        result
    }

    #[inline(never)]
    fn parse_assign_inner(&mut self) -> Result<Expr, Diagnostic> {
        let mut pending = Vec::new();
        let mut lhs = self.parse_conditional()?;
        while let Some(op) = self.peek()?.and_then(|t| match t.text.as_ref() {
            "=" => Some(None),
            "+=" => Some(Some(BinOp::Add)),
            "-=" => Some(Some(BinOp::Sub)),
            "*=" => Some(Some(BinOp::Mul)),
            "/=" => Some(Some(BinOp::Div)),
            "%=" => Some(Some(BinOp::Mod)),
            "&=" => Some(Some(BinOp::BitAnd)),
            "|=" => Some(Some(BinOp::BitOr)),
            "^=" => Some(Some(BinOp::BitXor)),
            "<<=" => Some(Some(BinOp::Shl)),
            ">>=" => Some(Some(BinOp::Shr)),
            _ => None,
        }) {
            if self.recursion_depth + pending.len() >= MAX_RECURSION_DEPTH {
                return Err(Diagnostic::coded(self.peek()?.expect("peeked assignment").span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "expression nesting exceeds the supported compiler recursion limit"));
            }
            self.take()?;
            pending.push((lhs, op));
            lhs = self.parse_conditional()?;
        }
        while let Some((left, op)) = pending.pop() {
            let span = if self.expression_spans {
                Span { lo: left.location().expect("located assignment lhs").lo,
                    hi: lhs.location().expect("located assignment rhs").hi }
            } else { Span::default() };
            let value = match op {
                Some(op) => Expr::CompoundAssign(op, Box::new(left), Box::new(lhs)),
                None => Expr::Assign(Box::new(left), Box::new(lhs)),
            };
            lhs = self.located(value, span);
        }
        Ok(lhs)
    }

    fn binary_op(text: &str) -> Option<(BinOp, u8)> {
        Some(match text {
            "||" => (BinOp::Or, 1),
            "&&" => (BinOp::And, 2),
            "|" => (BinOp::BitOr, 3),
            "^" => (BinOp::BitXor, 4),
            "&" => (BinOp::BitAnd, 5),
            "==" => (BinOp::Eq, 6),
            "!=" => (BinOp::Ne, 6),
            "<" => (BinOp::Lt, 7),
            "<=" => (BinOp::Le, 7),
            ">" => (BinOp::Gt, 7),
            ">=" => (BinOp::Ge, 7),
            "<<" => (BinOp::Shl, 8),
            ">>" => (BinOp::Shr, 8),
            "+" => (BinOp::Add, 9),
            "-" => (BinOp::Sub, 9),
            "*" => (BinOp::Mul, 10),
            "/" => (BinOp::Div, 10),
            "%" => (BinOp::Mod, 10),
            _ => return None,
        })
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, Diagnostic> {
        let mut lhs = self.parse_unary()?;
        while let Some((op, prec)) = self.peek()?.and_then(|t| Self::binary_op(t.text.as_ref())) {
            if prec < min_prec {
                break;
            }
            self.take()?;
            let rhs = self.parse_binary(prec + 1)?;
            let span = if self.expression_spans {
                Span {
                    lo: lhs.location().expect("located binary lhs").lo,
                    hi: rhs.location().expect("located binary rhs").hi,
                }
            } else { Span::default() };
            lhs = self.located(Expr::Binary(op, Box::new(lhs), Box::new(rhs)), span);
        }
        Ok(lhs)
    }

    /// The opening parenthesis has already been consumed. Reuse the normal
    /// compound-statement parser so typedef and ordinary name scopes are
    /// restored on both success and failure.
    fn parse_gnu_statement_expression(&mut self, open: Span) -> Result<Expr, Diagnostic> {
        self.require_gnu(open, "statement expression")?;
        let (block, _) = self.parse_block()?;
        let Stmt::Block(statements) = block else { unreachable!("parse_block returns Block") };
        let close = self.expect(")")?;
        Ok(self.located(Expr::StatementExpression(statements),
            Span { lo: open.lo, hi: close.span.hi }))
    }

    fn parse_unary(&mut self) -> Result<Expr, Diagnostic> {
        self.enter_recursion("expression")?;
        let result = self.parse_unary_inner();
        self.leave_recursion();
        result
    }

    fn parse_nested_unary(&mut self) -> Result<Expr, Diagnostic> {
        self.enter_recursion_weighted("expression", PREFIX_RECURSION_COST)?;
        let result = self.parse_unary();
        self.recursion_depth -= PREFIX_RECURSION_COST;
        result
    }

    #[inline(never)]
    fn parse_unary_inner(&mut self) -> Result<Expr, Diagnostic> {
        if self.peek()?.is_some_and(|t|t.text.as_ref()=="__extension__") {
            let marker=self.take()?.expect("peeked extension");
            let inner=self.in_extension(|p|p.parse_nested_unary())?;
            let hi=inner.location().map_or(marker.span.hi,|s|s.hi);
            return Ok(self.located(inner,Span{lo:marker.span.lo,hi}));
        }
        if self.peek()?.is_some_and(|token|
            matches!(token.text.as_ref(), "_Alignof" | "__alignof__" | "__alignof")) {
            return self.parse_alignment_expression();
        }
        if self.peek()?.is_some_and(|token| token.text.as_ref() == "sizeof") {
            return self.parse_sizeof_expression();
        }
        if let Some(increment) = self.peek()?.and_then(|t| match t.text.as_ref() {
            "++" => Some(true),
            "--" => Some(false),
            _ => None,
        }) {
            let prefix = self.take()?.expect("peeked update operator");
            let inner = self.parse_nested_unary()?;
            let end = inner.location().map_or(prefix.span.hi, |loc| loc.hi);
            return Ok(self.located(Expr::Update {
                target: Box::new(inner), increment, postfix: false,
            }, Span { lo: prefix.span.lo, hi: end }));
        }
        if let Some(op) = self.peek()?.and_then(|t| match t.text.as_ref() {
            "+" => Some(UnOp::Plus),
            "-" => Some(UnOp::Neg),
            "!" => Some(UnOp::Not),
            "~" => Some(UnOp::BitNot),
            "&" => Some(UnOp::Address),
            "*" => Some(UnOp::Deref),
            _ => None,
        }) {
            let prefix = self.take()?.expect("peeked prefix");
            let inner = self.parse_nested_unary()?;
            let end = inner.location().map_or(prefix.span.hi, |span| span.hi);
            return Ok(self.located(Expr::Unary(op, Box::new(inner)),
                Span { lo: prefix.span.lo, hi: end }));
        }
        self.parse_primary_postfix()
    }

    #[inline(never)]
    fn parse_alignment_expression(&mut self) -> Result<Expr, Diagnostic> {
            let keyword = self.take()?.expect("peeked alignment operator");
            if keyword.text.as_ref() != "_Alignof" {
                self.require_gnu(keyword.span, "GNU alignment operator")?;
            }
            self.expect("(")?;
            let (base, _) = self.parse_type()?.ok_or_else(||
                Diagnostic::new(keyword.span, "alignment requires a type name"))?;
            let (name, ty, nested, _) = self.parse_declarator_shape(true)?.finish(base);
            if !name.is_empty() || nested.is_some() {
                return Err(Diagnostic::coded(keyword.span,
                    DiagnosticCode::SyntaxExpectedExpression,
                    "alignment requires an abstract type-name declarator"));
            }
            let close = self.expect(")")?;
            Ok(self.located(Expr::AlignofType(ty),
                Span { lo: keyword.span.lo, hi: close.span.hi }))
        
    }

    #[inline(never)]
    fn parse_sizeof_expression(&mut self) -> Result<Expr, Diagnostic> {
            let keyword = self.take()?.expect("peeked sizeof");
            if self.peek()?.is_some_and(|t| t.text.as_ref() == "(") {
                let open = self.take()?.expect("peeked sizeof parenthesis");
                if self.peek()?.is_some_and(|t| t.text.as_ref() == "{") {
                    let operand = self.parse_gnu_statement_expression(open.span)?;
                    let operand = self.parse_postfix_suffixes(operand)?;
                    let hi = operand.location().map_or(open.span.hi, |span| span.hi);
                    return Ok(self.located(Expr::SizeofExpr(Box::new(operand)),
                        Span { lo: keyword.span.lo, hi }));
                }
                // A typedef-aware type-name lookahead is essential:
                // sizeof(T) and sizeof(variable) have different AST forms.
                let type_name = self.peek()?.is_some_and(|next| self.is_type_start(&next));
                if type_name {
                    let (base, _) = self.parse_type()?.expect("type-name lookahead");
                    let (name, ty, nested, _) = self.parse_declarator_shape(true)?.finish(base);
                    if !name.is_empty() || nested.is_some() {
                        return Err(Diagnostic::coded(keyword.span,
                            DiagnosticCode::SyntaxExpectedExpression,
                            "sizeof requires an abstract type-name declarator"));
                    }
                    let close = self.expect(")")?;
                    if self.peek()?.is_some_and(|token| token.text.as_ref() == "{") {
                        // sizeof (type){initializer} applies to the compound
                        // literal expression, not sizeof(type). The object
                        // itself remains unevaluated during sizeof.
                        let initializer = self.parse_initializer()?;
                        let hi = initializer.location().map_or(close.span.hi, |s| s.hi);
                        let compound = self.located(
                            Expr::CompoundLiteral(ty, Box::new(initializer)),
                            Span { lo: open.span.lo, hi });
                        let operand = self.parse_postfix_suffixes(compound)?;
                        let hi = operand.location().map_or(hi, |s| s.hi);
                        return Ok(self.located(Expr::SizeofExpr(Box::new(operand)),
                            Span { lo: keyword.span.lo, hi }));
                    }
                    return Ok(self.located(Expr::SizeofType(ty),
                        Span { lo: keyword.span.lo, hi: close.span.hi }));
                }
                let operand = self.parse_expr()?;
                let close = self.expect(")")?;
                let grouped = self.located(operand,
                    Span { lo: open.span.lo, hi: close.span.hi });
                let operand = self.parse_postfix_suffixes(grouped)?;
                let hi = operand.location().map_or(close.span.hi, |span| span.hi);
                return Ok(self.located(Expr::SizeofExpr(Box::new(operand)),
                    Span { lo: keyword.span.lo, hi }));
            }
            // sizeof unary-expression also accepts *p, ++x, string literals,
            // nested sizeof and other non-parenthesized unary expressions.
            let operand = self.parse_nested_unary()?;
            let end = operand.location().map_or(keyword.span.hi, |s| s.hi);
            Ok(self.located(Expr::SizeofExpr(Box::new(operand)),
                Span { lo: keyword.span.lo, hi: end }))
        
    }

    /// Parse a primary expression and its postfix operators separately from prefix dispatch.
    #[inline(never)]
    fn parse_primary_postfix(&mut self) -> Result<Expr, Diagnostic> {
        // Keep synchronization tokens available to the recovery path.
        if let Some(token) = self.peek()? {
            if matches!(token.text.as_ref(), ";" | "}") {
                return Err(Diagnostic::coded(token.span, DiagnosticCode::SyntaxExpectedExpression, "expected expression"));
            }
        }
        let expr = match self.take()? {
            Some(t) if t.kind == TokenKind::String => {
                // C translation phase 6 concatenates adjacent string tokens
                // into one array with exactly one final implicit NUL. Decode
                // each token independently so escapes never cross boundaries.
                let mut bytes = crate::string_literal::decode_narrow_string(t.text.as_ref())
                    .map_err(|reason| Diagnostic::coded(
                        t.span, DiagnosticCode::LexicalInvalidCharacter, reason))?;
                let mut end = t.span.hi;
                while matches!(self.peek()?, Some(next) if next.kind == TokenKind::String) {
                    let next = self.take()?.expect("peeked string token");
                    let fragment = crate::string_literal::decode_narrow_string(next.text.as_ref())
                        .map_err(|reason| Diagnostic::coded(
                            next.span, DiagnosticCode::LexicalInvalidCharacter, reason))?;
                    bytes.pop(); // remove only the previous implicit terminator
                    bytes.extend(fragment);
                    end = next.span.hi;
                }
                self.located(Expr::StringLiteral(bytes), Span { lo: t.span.lo, hi: end })
            }
            Some(t) if t.kind == TokenKind::Character => {
                let value = crate::char_literal::parse_ascii_character(t.text.as_ref())
                    .map_err(|reason| Diagnostic::coded(
                        t.span, DiagnosticCode::LexicalInvalidCharacter, reason))?;
                self.located(Expr::Int(value), t.span)
            }
            Some(t) if t.kind == TokenKind::FloatingNumber => {
                let rank = crate::floating_literal::floating_rank(t.text.as_ref())
                    .map_err(|reason| Diagnostic::coded(
                        t.span, DiagnosticCode::LexicalNumericSuffix, reason))?;
                self.located(Expr::FloatLiteral(t.text.to_string(), rank), t.span)
            }
            Some(t) if t.kind == TokenKind::Number => {
                let expr = crate::integer_literal::parse_integer_expression(t.text.as_ref())
                    .map_err(|reason| Diagnostic::coded(
                        t.span, DiagnosticCode::SyntaxIntegerOverflow, reason))?;
                self.located(expr, t.span)
            }
            Some(t) if self.is_identifier(&t) => {
                if t.text.as_ref() == "__builtin_va_arg" &&
                    self.peek()?.is_some_and(|next| next.text.as_ref() == "(")
                {
                    self.take()?;
                    let list = self.parse_assign()?;
                    self.expect(",")?;
                    let type_span = self.peek()?.map_or(self.eof_span(), |next| next.span);
                    let (base, _) = self.parse_type()?.ok_or_else(|| Diagnostic::coded(
                        type_span, DiagnosticCode::SyntaxInvalidDeclaration,
                        "__builtin_va_arg requires a type name"))?;
                    let (name, ty, nested, _) = self.parse_declarator_shape(true)?.finish(base);
                    if !name.is_empty() || nested.is_some() {
                        return Err(Diagnostic::coded(type_span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "__builtin_va_arg requires an abstract type-name declarator"));
                    }
                    let close = self.expect(")")?;
                    self.located(Expr::BuiltinVaArg { list: Box::new(list), ty },
                        Span { lo: t.span.lo, hi: close.span.hi })
                } else {
                    self.located(Expr::Name(t.text.to_string()), t.span)
                }
            },
            Some(t) if t.text.as_ref() == "(" => self.parse_parenthesized(t.span)?,
            Some(t) => return Err(Diagnostic::coded(
                t.span, DiagnosticCode::SyntaxExpectedExpression, "expected expression")),
            None => return Err(Diagnostic::coded(
                self.eof_span(), DiagnosticCode::SyntaxExpectedExpression, "expected expression")),
        };
        self.parse_postfix_suffixes(expr)
    }

    /// Apply calls, subscripts, member selection and updates to a primary
    /// expression, including grouped and compound-literal sizeof operands.
    fn parse_postfix_suffixes(&mut self, mut expr: Expr) -> Result<Expr, Diagnostic> {
        loop {
            match self.peek()?.map(|t| t.text).as_deref() {
                Some("(") => {
                    self.take()?;
                    let mut args = Vec::new();
                    if !self.peek()?.is_some_and(|t| t.text.as_ref() == ")") {
                        loop {
                            args.push(self.parse_assign()?);
                            if !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                                break;
                            }
                            self.take()?;
                        }
                    }
                    let close = self.expect(")")?;
                    let start = expr.location().map_or(close.span.lo, |span| span.lo);
                    expr = self.located(Expr::Call(Box::new(expr), args),
                        Span { lo: start, hi: close.span.hi });
                }
                Some("[") => {
                    self.take()?;
                    let index = self.parse_expr()?;
                    let close = self.expect("]")?;
                    let start = expr.location().map_or(close.span.lo, |span| span.lo);
                    expr = self.located(Expr::Index(Box::new(expr), Box::new(index)),
                        Span { lo: start, hi: close.span.hi });
                }
                Some(".") | Some("->") => {
                    let arrow = self.take()?.expect("peeked operator").text.as_ref() == "->";
                    let token = self.take()?.ok_or_else(||
                        Diagnostic::new(self.eof_span(), "expected structure member name"))?;
                    if !self.is_identifier(&token) {
                        return Err(Diagnostic::new(token.span, "expected structure member name"));
                    }
                    let start = expr.location().map_or(token.span.lo, |span| span.lo);
                    expr = self.located(Expr::Member(Box::new(expr), token.text.to_string(), arrow),
                        Span { lo: start, hi: token.span.hi });
                }
                Some("++") | Some("--") => {
                    let token = self.take()?.expect("peeked postfix update");
                    let start = expr.location().map_or(token.span.lo, |loc| loc.lo);
                    expr = self.located(Expr::Update {
                        target: Box::new(expr),
                        increment: token.text.as_ref() == "++",
                        postfix: true,
                    }, Span { lo: start, hi: token.span.hi });
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    /// Isolate parenthesized expressions from the large unary dispatch frame.
    #[inline(never)]
    fn parse_parenthesized(&mut self, open: Span) -> Result<Expr, Diagnostic> {
        if self.peek()?.is_some_and(|next| next.text.as_ref() == "{") {
            return self.parse_gnu_statement_expression(open);
        }
        if self.peek()?.is_some_and(|next| self.is_type_start(&next)) {
            return self.parse_cast_or_compound_literal(open);
        }
        let expression = self.parse_expr()?;
        let close = self.expect(")")?;
        Ok(self.located(expression, Span { lo: open.lo, hi: close.span.hi }))
    }

    /// Keep declarator and initializer temporaries out of ordinary grouping.
    #[inline(never)]
    fn parse_cast_or_compound_literal(&mut self, open: Span) -> Result<Expr, Diagnostic> {
        let (base, _) = self.parse_type()?.expect("type-name lookahead");
        let (name, ty, nested, _) = self.parse_declarator_shape(true)?.finish(base);
        if !name.is_empty() || nested.is_some() {
            return Err(Diagnostic::coded(open,
                DiagnosticCode::SyntaxInvalidDeclaration,
                "cast requires an abstract type-name declarator"));
        }
        let close = self.expect(")")?;
        if self.peek()?.is_some_and(|token| token.text.as_ref() == "{") {
            let initializer = self.parse_initializer()?;
            let hi = initializer.location().map_or(close.span.hi, |span| span.hi);
            Ok(self.located(Expr::CompoundLiteral(ty, Box::new(initializer)),
                Span { lo: open.lo, hi }))
        } else {
            let operand = self.parse_nested_unary()?;
            let hi = operand.location().map_or(close.span.hi, |span| span.hi);
            Ok(self.located(Expr::Cast(ty, Box::new(operand)),
                Span { lo: open.lo, hi }))
        }
    }

    /// Parse GNU declarator attributes as a bounded, structured list.
    ///
    /// Only annotations that are safe to *not* exploit for optimization or
    /// diagnostics are accepted. Layout, ABI, control-flow and unknown
    /// attributes fail closed; they must not disappear silently.
    /// Preserve an explicit GNU minimum alignment for target-aware checking.
    fn parse_gnu_alignment(&mut self, span:Span)->Result<MemberAlignment,Diagnostic> {
        self.expect("(")?;
        let alignment = if self.peek()?.is_some_and(|t|
            matches!(t.text.as_ref(), "__alignof__" | "__alignof" | "_Alignof")) {
            self.take()?;
            self.expect("(")?;
            let (base, _) = self.parse_type()?.ok_or_else(||
                Diagnostic::new(self.eof_span(), "alignment requires a type name"))?;
            let (name, ty, params, _) = self.parse_declarator_shape(true)?.finish(base);
            if !name.is_empty() || params.is_some() {
                return Err(Diagnostic::new(span, "alignment requires an abstract type name"));
            }
            self.expect(")")?;
            MemberAlignment::AlignOf(Box::new(ty))
        } else {
            MemberAlignment::Constant(Box::new(self.parse_assign()?))
        };
        self.expect(")")?;
        Ok(alignment)
    }

    fn parse_gnu_declarator_attributes(&mut self, function_params: Option<(usize, bool)>,
        decl_type: Option<&mut Type>, local_attributes: Option<&mut SymbolAttributes>)
        -> Result<(), Diagnostic>
    {
        self.parse_gnu_attributes(function_params, decl_type, None, None, false, local_attributes)
    }

    /// Parse the common GNU attribute list with the appropriate layout owner.
    /// `file_prefix` marks the file-scope prefix positions that run before
    /// the declarator is known; bare advisory function attributes there are
    /// deferred to the completed declarator instead of rejected immediately
    /// (bingordo/compiler#10623).
    fn parse_gnu_attributes(&mut self, function_params: Option<(usize, bool)>,
        mut decl_type: Option<&mut Type>, mut aggregate_alignments: Option<&mut Vec<MemberAlignment>>, mut symbol_attributes: Option<&mut SymbolAttributes>,
        file_prefix: bool, mut local_attributes: Option<&mut SymbolAttributes>)
        -> Result<(), Diagnostic>
    {
        let function = function_params.is_some();
        let start = self.take()?.expect("peeked GNU attribute").span;
        self.require_gnu(start,"__attribute__")?;
        self.expect("(")?;
        self.expect("(")?;
        loop {
            let token = self.peek()?.ok_or_else(|| Diagnostic::coded(
                self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                "unterminated GNU attribute list"
            ))?;
            if token.text.as_ref() == ")" {
                self.take()?;
                break;
            }
            // Empty attribute slots, including __attribute__(()) and
            // macro-expanded gaps, are GNU no-ops.
            if token.text.as_ref() == "," {
                self.take()?;
                continue;
            }
            if !matches!(token.kind, TokenKind::Identifier | TokenKind::TypedefName) {
                return Err(Diagnostic::coded(token.span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "expected GNU attribute identifier"));
            }
            self.take()?;
            let name = gnu_attribute_spelling(token.text.as_ref());
            match name {
                "weak" | "compiler_comdat" | "visibility" => {
                    let attrs = symbol_attributes.as_deref_mut().ok_or_else(||
                        Diagnostic::new(token.span, "GNU symbol attribute requires a file-scope declarator"))?;
                    match name {
                        "weak" => {
                            if attrs.weak { return Err(Diagnostic::new(token.span, "duplicate weak attribute")); }
                            attrs.weak = true;
                        }
                        "compiler_comdat" => {
                            if attrs.comdat { return Err(Diagnostic::new(token.span, "duplicate compiler_comdat attribute")); }
                            attrs.comdat = true;
                        }
                        _ => {
                            if attrs.visibility.is_some() { return Err(Diagnostic::new(token.span, "duplicate visibility attribute")); }
                            self.expect("(")?;
                            let value = self.take()?.ok_or_else(|| Diagnostic::new(self.eof_span(), "expected visibility string"))?;
                            attrs.visibility = Some(match value.text.as_ref() {
                                "\"default\"" => SymbolVisibility::Default,
                                "\"hidden\"" => SymbolVisibility::Hidden,
                                "\"protected\"" => SymbolVisibility::Protected,
                                _ => return Err(Diagnostic::new(value.span, "unsupported visibility (expected default/hidden/protected)")),
                            });
                            self.expect(")")?;
                        }
                    }
                }
                // These are optional compiler optimization or diagnostic
                // promises. Ignoring them is conservative for generated code.
                "malloc" => {
                    // GNU malloc(deallocator[, ptr-index]) is a declaration-only
                    // allocation/deallocation annotation, not an ABI change.
                    // The index defaults to the first parameter when omitted.
                    if !function {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "malloc attribute requires a function declaration"));
                    }
                    if self.peek()?.is_some_and(|t| t.text.as_ref() == "(") {
                        self.take()?;
                        let deallocator = self.take()?.ok_or_else(|| Diagnostic::coded(
                            self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                            "expected malloc deallocator function identifier"
                        ))?;
                        if !matches!(deallocator.kind, TokenKind::Identifier | TokenKind::TypedefName) {
                            return Err(Diagnostic::coded(deallocator.span,
                                DiagnosticCode::SyntaxInvalidDeclaration,
                                "malloc deallocator must be a function identifier"));
                        }
                        if self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                            self.take()?;
                            if self.peek()?.is_some_and(|t| t.text.as_ref() == "+") {
                                self.take()?;
                            }
                            let arg = self.take()?.ok_or_else(|| Diagnostic::coded(
                                self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                                "expected malloc deallocator argument position"
                            ))?;
                            let index = if arg.kind == TokenKind::Number {
                                crate::integer_literal::decode_integer_literal(arg.text.as_ref())
                                    .ok()
                                    .and_then(|literal| usize::try_from(literal.value).ok())
                                    .filter(|index| *index > 0)
                            } else {
                                None
                            };
                            if index.is_none() {
                                return Err(Diagnostic::coded(arg.span,
                                    DiagnosticCode::SyntaxInvalidDeclaration,
                                    "malloc deallocator position must be a positive decimal integer"));
                            }
                        }
                        self.expect(")")?;
                    }
                }
                // `unused` is valid on functions, parameters, and objects;
                // retain it as declarator metadata so diagnostics honor it.
                "unused" => {
                    if self.peek()?.is_some_and(|t| t.text.as_ref() == "(") {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            format!("unsupported arguments to GNU attribute '{}'", token.text.as_ref())));
                    }
                    if let Some(attrs) = symbol_attributes.as_deref_mut() {
                        attrs.unused = true;
                    }
                    if let Some(attrs) = local_attributes.as_deref_mut() {
                        attrs.unused = true;
                    }
                }
                // Preserve file-scope noreturn as a declaration fact, not a
                // function type qualifier. Keep other declarator contexts
                // conservative until they have a checked metadata owner.
                "noreturn" => {
                    if self.peek()?.is_some_and(|t| t.text.as_ref() == "(") {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "noreturn attribute takes no arguments"));
                    }
                    if let Some(attrs) = symbol_attributes.as_deref_mut() {
                        attrs.noreturn = true;
                    }
                }
                // Other advisory annotations remain conservative. `noclone`
                // constrains interprocedural clone creation and `artificial`
                // marks debug/diagnostic artificiality (bingordo/compiler#10623).
                // Neither consumer of this AST creates function clones --
                // the optimizers that inline substitute call sites and
                // preserve out-of-line definitions -- and no emitted debug
                // format models artificial frames, so accepting the bare
                // spellings cannot change generated code. Argument-bearing
                // uses stay fail-closed like their neighbors.
                "nothrow" | "leaf" | "pure" | "const" | "cold"
                | "warn_unused_result" | "deprecated"
                | "returns_nonnull" | "noclone" | "artificial" => {
                    if self.peek()?.is_some_and(|t| t.text.as_ref() == "(") {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            format!("unsupported arguments to GNU attribute '{}'", token.text.as_ref())));
                    }
                }
                "format" => {
                    // GNU format(archetype, format-argument, first-to-check)
                    // describes compile-time format diagnostics, not the ABI.
                    // Validate the prototype and all operands before dropping
                    // this advisory annotation. Unknown kinds fail closed.
                    let Some((fixed, variadic)) = function_params else {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "format attribute requires a function prototype"));
                    };
                    self.expect("(")?;
                    let kind = self.take()?.ok_or_else(|| Diagnostic::coded(
                        self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                        "expected GNU format archetype"
                    ))?;
                    if !matches!(gnu_attribute_spelling(kind.text.as_ref()),
                        "printf" | "gnu_printf" | "scanf" | "gnu_scanf")
                    {
                        return Err(Diagnostic::coded(kind.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "unsupported GNU format archetype"));
                    }
                    self.expect(",")?;
                    let position = self.take()?.ok_or_else(|| Diagnostic::coded(
                        self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                        "expected format string parameter index"
                    ))?;
                    let format_index = if position.kind == TokenKind::Number &&
                        position.text.bytes().all(|b| b.is_ascii_digit())
                    {
                        position.text.parse::<usize>().ok().filter(|n| *n > 0 && *n <= fixed)
                    } else { None };
                    let Some(format_index) = format_index else {
                        return Err(Diagnostic::coded(position.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "format string index must name a fixed parameter"));
                    };
                    self.expect(",")?;
                    let argument = self.take()?.ok_or_else(|| Diagnostic::coded(
                        self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                        "expected first format argument position"
                    ))?;
                    let first_index = if argument.kind == TokenKind::Number &&
                        argument.text.bytes().all(|b| b.is_ascii_digit())
                    {
                        argument.text.parse::<usize>().ok()
                    } else { None };
                    let valid = first_index.is_some_and(|n|
                        if n == 0 { true } else {
                            variadic && n == fixed.saturating_add(1) && n > format_index
                        }
                    );
                    if !valid {
                        return Err(Diagnostic::coded(argument.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "format first-to-check index must be zero or the first ellipsis argument"));
                    }
                    self.expect(")")?;
                }
                "alloc_size" | "alloc_align" => {
                    // GNU alloc_size(i[,j]) and alloc_align(i) describe
                    // allocation sizes and alignment for diagnostics and
                    // optional optimization. Their omission is conservative
                    // and never changes calling convention or object layout.
                    // Check only documented parameter-index forms.
                    let Some((fixed, _)) = function_params else {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "allocation attribute requires a function prototype"));
                    };
                    self.expect("(")?;
                    let mut positions = Vec::new();
                    let max_positions = if name == "alloc_align" { 1 } else { 2 };
                    loop {
                        let index = self.take()?.ok_or_else(|| Diagnostic::coded(
                            self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                            "expected allocation attribute parameter index"))?;
                        let n = if index.kind == TokenKind::Number &&
                            index.text.bytes().all(|b| b.is_ascii_digit())
                        {
                            index.text.parse::<usize>().ok()
                        } else { None };
                        if !n.is_some_and(|n| n > 0 && n <= fixed && !positions.contains(&n)) {
                            return Err(Diagnostic::coded(index.span,
                                DiagnosticCode::SyntaxInvalidDeclaration,
                                "allocation attribute index must name a distinct fixed parameter"));
                        }
                        positions.push(n.unwrap());
                        if positions.len() == max_positions ||
                            !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                            break;
                        }
                        self.take()?;
                    }
                    self.expect(")")?;
                }
                "nonnull" => {
                    if self.peek()?.is_some_and(|t| t.text.as_ref() == "(") {
                        self.take()?;
                        // No arguments denotes all pointer parameters.
                        if !self.peek()?.is_some_and(|t| t.text.as_ref() == ")") {
                            loop {
                                let argument = self.take()?.ok_or_else(|| Diagnostic::coded(
                                    self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                                    "expected nonnull parameter position"
                                ))?;
                                let position = argument.text.parse::<usize>().ok()
                                    .filter(|position| *position != 0);
                                if argument.kind != TokenKind::Number || position.is_none() {
                                    return Err(Diagnostic::coded(argument.span,
                                        DiagnosticCode::SyntaxInvalidDeclaration,
                                        "nonnull attribute requires positive integer parameter positions"));
                                }
                                if !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") { break; }
                                self.take()?;
                            }
                        }
                        self.expect(")")?;
                    }
                }
                "access" => {
                    // GCC access(mode, pointer-parameter[, size-parameter])
                    // annotates diagnostics and optional optimization; it
                    // does not change function calling convention, layout or
                    // runtime behavior. Ignore only this *validated* form,
                    // preserving the normal checked parameter types. Do not
                    // generalize this to arbitrary GNU attributes.
                    self.expect("(")?;
                    let mode = self.take()?.ok_or_else(|| Diagnostic::coded(
                        self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                        "expected access mode"
                    ))?;
                    if !matches!(gnu_attribute_spelling(mode.text.as_ref()),
                        "read_only" | "write_only" | "read_write" | "none")
                    {
                        return Err(Diagnostic::coded(mode.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "unsupported access attribute mode"));
                    }
                    self.expect(",")?;
                    for position in 0..2 {
                        let argument = self.take()?.ok_or_else(|| Diagnostic::coded(
                            self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                            "expected access attribute parameter index"
                        ))?;
                        let valid = argument.kind == TokenKind::Number &&
                            argument.text.parse::<usize>().ok().is_some_and(|n| n != 0);
                        if !valid {
                            return Err(Diagnostic::coded(argument.span,
                                DiagnosticCode::SyntaxInvalidDeclaration,
                                "access attribute requires positive integer parameter indexes"));
                        }
                        if position == 1 || !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                            break;
                        }
                        self.take()?;
                    }
                    self.expect(")")?;
                }
                "aligned" => {
                    if function {
                        return Err(Diagnostic::coded(token.span,DiagnosticCode::SyntaxInvalidDeclaration,"unsupported GNU attribute: function alignment requires backend support"));
                    }
                    let alignment=self.parse_gnu_alignment(token.span)?;
                    if let Some(requests)=aggregate_alignments.as_deref_mut() {
                        requests.push(alignment);
                    } else {
                        let declared=decl_type.as_deref_mut().ok_or_else(||
                            Diagnostic::new(token.span,"GNU alignment requires an object declarator"))?;
                        *declared=Type::MemberAligned(Box::new(declared.clone()),alignment);
                    }
                }
                "mode" => {
                    // GCC's __mode__(__word__) on a signed/unsigned int
                    // declaration chooses the target's signed/unsigned word
                    // integer type. On supported LP64/ILP32 ABIs C long has
                    // pointer width. Preserve the resulting type in the AST:
                    // silently ignoring this would make glibc register_t
                    // only 32-bit on x86_64. Other modes remain unsupported.
                    self.expect("(")?;
                    let mode = self.take()?.ok_or_else(|| Diagnostic::coded(
                        self.eof_span(), DiagnosticCode::SyntaxInvalidDeclaration,
                        "expected GNU integer mode"))?;
                    if gnu_attribute_spelling(mode.text.as_ref()) != "word" {
                        return Err(Diagnostic::coded(mode.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "unsupported GNU integer mode (possible ABI or semantic effect)"));
                    }
                    self.expect(")")?;
                    let Some(declared) = decl_type.as_deref_mut() else {
                        return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "GNU word mode requires a complete integer declarator"));
                    };
                    let replacement = match &*declared {
                        Type::Int => Type::Long,
                        Type::Signed(inner) if matches!(inner.as_ref(), Type::Int) =>
                            Type::Signed(Box::new(Type::Long)),
                        Type::Unsigned(inner) if matches!(inner.as_ref(), Type::Int) =>
                            Type::Unsigned(Box::new(Type::Long)),
                        _ => return Err(Diagnostic::coded(token.span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "GNU word mode requires a signed or unsigned int base type")),
                    };
                    *declared = replacement;
                }
                // Keep returns_twice, packed/vector_size, section
                // and calling-convention annotations fail-closed: unlike
                // noreturn, these may change observable semantics or ABI.
                // 'packed', 'vector_size', 'section',
                // 'ms_abi', 'sysv_abi' or unknown ABI-affecting extensions.
                _ => return Err(Diagnostic::coded(token.span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    format!("unsupported GNU attribute '{}' (possible ABI or semantic effect)",
                        token.text.as_ref()))),
            }
            let unused_object = name == "unused"
                && (symbol_attributes.is_some() || local_attributes.is_some());
            if !function && !matches!(name,"mode"|"aligned"|"weak"|"visibility"|"compiler_comdat")
                && !(name == "noreturn" && symbol_attributes.is_some())
                && !unused_object {
                if file_prefix && is_deferrable_prefix_function_attribute(name) {
                    // GCC attaches a prefix attribute list to the declaration
                    // that follows; whether that declarator is a function is
                    // known only once it completes, so record the entry and
                    // diagnose invalid placement at declaration completion
                    // with this same diagnostic (bingordo/compiler#10623).
                    self.prefix_function_attributes.push(token.span);
                } else {
                    return Err(Diagnostic::coded(token.span,
                        DiagnosticCode::SyntaxInvalidDeclaration,
                        "GNU function attribute requires a function declarator"));
                }
            }
            if self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                self.take()?;
            } else if !self.peek()?.is_some_and(|t| t.text.as_ref() == ")") {
                let span = self.peek()?.map_or(self.eof_span(), |t| t.span);
                return Err(Diagnostic::coded(span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "expected ',' or ')' in GNU attribute list"));
            }
        }
        self.expect(")")?;
        Ok(())
    }

    /// Parse C declarator binding order independently of the base type.
    /// Named declarators are required for ordinary definitions and declarations;
    /// parameter declarators may omit their name.
    fn parse_declarator_shape(&mut self, allow_abstract: bool) -> Result<Declarator, Diagnostic> {
        self.parse_declarator_shape_impl(allow_abstract, false)
    }

    fn parse_declarator_shape_impl(&mut self, allow_abstract: bool, allow_old_style: bool) -> Result<Declarator, Diagnostic> {
        self.parse_declarator_with_attributes(allow_abstract, allow_old_style, None)
    }

    fn parse_declarator_with_attributes(&mut self, allow_abstract: bool, allow_old_style: bool,
        attributes: Option<&mut SymbolAttributes>) -> Result<Declarator, Diagnostic> {
        self.enter_recursion("declarator")?;
        let result = self.parse_declarator_shape_inner(allow_abstract, allow_old_style, attributes);
        self.leave_recursion();
        result
    }

    fn parse_declarator_shape_inner(&mut self, allow_abstract: bool, allow_old_style: bool, mut attributes: Option<&mut SymbolAttributes>) -> Result<Declarator, Diagnostic> {
        let mut stars = Vec::new();
        while self.peek()?.is_some_and(|token| token.text.as_ref() == "*") {
            self.take()?;
            stars.push(self.parse_qualifiers()?);
        }
        let mut direct = if self.peek()?.is_some_and(|token| token.text.as_ref() == "(") {
            self.take()?;
            // In an abstract declarator, '(' followed by a type specifier
            // begins a function parameter list, not a grouped declarator.
            // A typedef name in this ambiguous parameter context denotes
            // a type (C99 6.7.5.3). '*' or '[' still starts grouping.
            let parameter_list = allow_abstract && self.peek()?.is_some_and(|token|
                self.is_type_start(&token)
                || matches!(token.text.as_ref(), ")" | "register"));
            if parameter_list {
                let unprototyped = self.peek()?.is_some_and(|t| t.text.as_ref() == ")");
                let (params, variadic) = self.parse_parameter_list()?;
                self.expect(")")?;
                Declarator::Function(Box::new(Declarator::Name(String::new(), None)),
                    params, variadic, unprototyped)
            } else {
                let inner = self.parse_declarator_with_attributes(allow_abstract, allow_old_style, attributes.as_deref_mut())?;
                self.expect(")")?;
                inner
            }
        } else if let Some(token) = self.peek()?.filter(|token| self.is_identifier(token)) {
            self.take()?;
            Declarator::Name(token.text.to_string(), self.expression_spans.then_some(token.span))
        } else if allow_abstract {
            Declarator::Name(String::new(), None)
        } else {
            let span = self.peek()?.map_or(self.eof_span(), |token| token.span);
            return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxExpectedDeclarator,
                "expected identifier in declarator"));
        };

        loop {
            if self.peek()?.is_some_and(|token| token.text.as_ref() == "[") {
                self.take()?;
                let bound = if self.peek()?.is_some_and(|token| token.text.as_ref() == "]") {
                    None
                } else {
                    let bound = self.parse_expr()?;
                    Some(if self.gnu_extensions == GnuExtensions::Disabled && !self.extension_scope {
                        Expr::IsoArrayBound(Box::new(bound))
                    } else { bound })
                };
                self.expect("]")?;
                direct = Declarator::Array(Box::new(direct), bound);
            } else if self.peek()?.is_some_and(|token| token.text.as_ref() == "(") {
                self.take()?;
                let identifiers = allow_old_style && matches!(&direct, Declarator::Name(..))
                    && self.peek()?.is_some_and(|t| t.kind == TokenKind::Identifier
                        && !self.is_keyword(t.text.as_ref()));
                let unprototyped = identifiers || self.peek()?.is_some_and(|t| t.text.as_ref() == ")");
                let (params, variadic) = if identifiers {
                    (self.parse_identifier_parameters()?, false)
                } else { self.parse_parameter_list()? };
                self.expect(")")?;
                direct = Declarator::Function(Box::new(direct), params, variadic, unprototyped);
            } else if matches!(&direct, Declarator::Function(_, _, _, _))
                && self.peek()?.is_some_and(|token|
                    token.text.as_ref() == "__attribute__" || token.text.as_ref() == "__attribute")
            {
                self.parse_gnu_attributes(
                    match &direct {
                        Declarator::Function(_, params, variadic, _) => Some((params.len(), *variadic)),
                        _ => None,
                    }, None, None, attributes.as_deref_mut(), false, None
                )?;
            } else {
                break;
            }
        }
        // The first written '*' is the outermost pointer. Apply the
        // declarator operators in reverse so that 'int **const p' qualifies
        // the pointer variable, not its inner pointee pointer.
        for qualifiers in stars.into_iter().rev() {
            direct = Declarator::Pointer(Box::new(direct), qualifiers);
        }
        Ok(direct)
    }

    /// GNU declaration symbol alias. This changes the ELF symbol, so unlike
    /// advisory GNU attributes it must be preserved through native lowering.
    /// GCC accepts adjacent string literals, including an empty prefix.
    fn parse_asm_linkage_label(&mut self) -> Result<Option<String>, Diagnostic> {
        if !self.peek()?.is_some_and(|t| matches!(t.text.as_ref(), "asm" | "__asm__" | "__asm")) {
            return Ok(None);
        }
        let keyword = self.take()?.expect("peeked asm");
        self.require_gnu(keyword.span,"asm linker label")?;
        self.expect("(")?;
        let mut bytes = Vec::new();
        let mut fragments = 0usize;
        while self.peek()?.is_some_and(|t| t.kind == TokenKind::String) {
            let token = self.take()?.expect("peeked string");
            let decoded = crate::string_literal::decode_narrow_string(token.text.as_ref())
                .map_err(|reason| Diagnostic::coded(token.span,
                    DiagnosticCode::LexicalInvalidCharacter, reason))?;
            if decoded[..decoded.len().saturating_sub(1)].contains(&0) {
                return Err(Diagnostic::coded(token.span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "GNU asm linker symbol cannot contain NUL"));
            }
            bytes.extend_from_slice(&decoded[..decoded.len()-1]);
            fragments += 1;
        }
        if fragments == 0 || bytes.is_empty() {
            return Err(Diagnostic::coded(keyword.span,
                DiagnosticCode::SyntaxInvalidDeclaration,
                "GNU asm linker label requires a nonempty string literal"));
        }
        self.expect(")")?;
        let name = String::from_utf8(bytes).map_err(|_| Diagnostic::coded(
            keyword.span, DiagnosticCode::SyntaxInvalidDeclaration,
            "GNU asm linker label must be UTF-8"))?;
        Ok(Some(name))
    }

    // Identifier-list definitions are parsed only on file-scope declarators.
    // Void placeholders cannot escape into the semantic checker: the following
    // declaration list must supply exactly one declaration for each name.
    fn parse_identifier_parameters(&mut self) -> Result<Vec<Decl>, Diagnostic> {
        let mut params: Vec<Decl> = Vec::new();
        loop {
            let token = self.take()?.ok_or_else(|| Diagnostic::new(self.eof_span(), "expected parameter identifier"))?;
            if token.kind != TokenKind::Identifier || self.is_keyword(token.text.as_ref()) {
                return Err(Diagnostic::new(token.span, "expected old-style parameter identifier"));
            }
            let name = token.text.to_string();
            if params.iter().any(|p| p.name == name) {
                return Err(Diagnostic::new(token.span, "duplicate old-style parameter identifier"));
            }
            params.push(Decl { symbol_attributes: SymbolAttributes::default(), storage: StorageClass::Default, is_inline: false, name,
                name_span: self.expression_spans.then_some(token.span), ty: Type::Void,
                implicit_int: false, asm_label: None, init: None, span: token.span });
            if !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") { break; }
            self.take()?;
        }
        Ok(params)
    }

    fn parse_parameter_list(&mut self) -> Result<(Vec<Decl>, bool), Diagnostic> {
        let mut params = Vec::new();
        if self.peek()?.is_some_and(|token| token.text.as_ref() == ")") {
            return Ok((params, false));
        }
        loop {
            let mut parameter_attributes = SymbolAttributes::default();
            self.parse_local_prefix_attributes(&mut parameter_attributes)?;
            let token_span = self.peek()?.map_or(self.eof_span(), |token| token.span);
            if self.peek()?.is_some_and(|token| matches!(token.text.as_ref(), "," | ")")) {
                return Err(Diagnostic::coded(token_span, DiagnosticCode::SyntaxExpectedParameter,
                    "expected parameter type"));
            }
            let storage = if self.peek()?.is_some_and(|t| t.text.as_ref() == "register") {
                self.take()?;
                StorageClass::Register
            } else {
                StorageClass::Default
            };
            self.parse_local_prefix_attributes(&mut parameter_attributes)?;
            let (base, lo) = self.parse_type()?
                .ok_or_else(|| Diagnostic::coded(self.eof_span(),
                    DiagnosticCode::SyntaxExpectedParameter, "expected parameter type"))?;
            // The entire parameter list (void) denotes no parameters.
            if base == Type::Void && params.is_empty() && storage == StorageClass::Default {
                if self.peek()?.is_some_and(|token| token.text.as_ref() == ")") {
                    return Ok((params, false));
                }
                // An incomplete (void at EOF is a missing ')', not an
                // invalid void parameter with an absent declarator.
                if self.peek()?.is_none() {
                    return Err(Diagnostic::new(self.eof_span(), "expected ')'"));
                }
            }
            self.parse_local_prefix_attributes(&mut parameter_attributes)?;
            let (name, mut ty, _, name_span) = self.parse_declarator_shape(true)?.finish(base);
            self.parse_local_declarator_attributes(&mut ty, &mut parameter_attributes)?;
            if ty == Type::Void {
                return Err(Diagnostic::coded(token_span, DiagnosticCode::SyntaxExpectedParameter,
                    "parameter cannot have void type"));
            }
            params.push(Decl { symbol_attributes: parameter_attributes,
                is_inline: false,
                storage,
                name,
                name_span,
                ty,
                implicit_int: false,
                asm_label: None,
                init: None,
                span: Span { lo, hi: lo },
            });
            if !self.peek()?.is_some_and(|token| token.text.as_ref() == ",") {
                break;
            }
            self.take()?;
            if self.peek()?.is_some_and(|token| token.text.as_ref() == "...") {
                self.take()?;
                return Ok((params, true));
            }
        }
        Ok((params, false))
    }

    /// Parse C braced initializers recursively without enabling comma
    /// expressions in the ordinary expression grammar.
    fn parse_initializer(&mut self) -> Result<Expr, Diagnostic> {
        self.enter_recursion("initializer")?;
        let result = self.parse_initializer_inner();
        self.leave_recursion();
        result
    }

    fn parse_initializer_inner(&mut self) -> Result<Expr, Diagnostic> {
        if !self.peek()?.is_some_and(|t| t.text.as_ref() == "{") {
            return self.parse_assign();
        }
        let open = self.take()?.expect("peeked opening brace");
        let mut values = Vec::new();
        if self.peek()?.is_some_and(|t| t.text.as_ref() == "}") {
            return Err(Diagnostic::new(self.peek()?.expect("peeked").span,
                "empty aggregate initializers are unsupported"));
        }
        loop {
            let mut path = Vec::new();
            let start = self.peek()?.map_or(self.eof_span(), |t| t.span);
            while let Some(token) = self.peek()? {
                match token.text.as_ref() {
                    "." => {
                        self.take()?;
                        let field = self.take()?.ok_or_else(||
                            Diagnostic::new(self.eof_span(), "expected field designator name"))?;
                        if !self.is_identifier(&field) {
                            return Err(Diagnostic::new(field.span, "expected field designator name"));
                        }
                        path.push(Designator::Field(field.text.to_string()));
                    }
                    "[" => {
                        self.take()?;
                        let expr = self.parse_conditional()?;
                        self.expect("]")?;
                        path.push(Designator::Index(Box::new(expr)));
                    }
                    _ => break,
                }
            }
            let value = if path.is_empty() {
                self.parse_initializer()?
            } else {
                self.expect("=")?;
                let value = self.parse_initializer()?;
                self.located(Expr::Designated { path, value: Box::new(value) },
                    Span { lo: start.lo, hi: start.hi })
            };
            values.push(value);
            if !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") { break; }
            self.take()?;
            if self.peek()?.is_some_and(|t| t.text.as_ref() == "}") { break; }
        }
        let close = self.expect("}")?;
        Ok(self.located(Expr::Initializer(values),
            Span { lo: open.span.lo, hi: close.span.hi }))
    }

    /// Apply trailing declarator attributes consistently for block objects,
    /// including tag-based declarations and each comma-separated declarator.
    fn parse_local_declarator_attributes(&mut self, ty: &mut Type,
        attributes: &mut SymbolAttributes) -> Result<(), Diagnostic> {
        while self.peek()?.is_some_and(|t|
            matches!(t.text.as_ref(),"__attribute__"|"__attribute")) {
            let signature=match ty {
                Type::Function{params,..}=>Some((params.len(),false)),
                Type::VariadicFunction{params,..}=>Some((params.len(),true)),
                _=>None,
            };
            self.parse_gnu_declarator_attributes(signature, Some(ty), Some(attributes))?;
        }
        Ok(())
    }

    /// Parse GNU attributes in a local-declaration prefix position. Only
    /// attributes valid on non-function objects carry checked metadata; the
    /// existing per-attribute placement gates remain unchanged.
    fn parse_local_prefix_attributes(&mut self,
        attributes: &mut SymbolAttributes) -> Result<(), Diagnostic> {
        while self.peek()?.is_some_and(|t|
            matches!(t.text.as_ref(), "__attribute__" | "__attribute")) {
            self.parse_gnu_attributes(None, None, None, None, false, Some(attributes))?;
        }
        Ok(())
    }

    /// Whether a common declaration specifier contains an aggregate or enum
    /// definition whose resolution has declaration-group identity.
    fn contains_declaration_definition(ty: &Type) -> bool {
        match ty {
            Type::Struct { .. } | Type::Union { .. } | Type::Enum { .. } => true,
            Type::TypeOfType(inner) | Type::Qualified(inner, _)
            | Type::Atomic(inner) | Type::Signed(inner) | Type::Unsigned(inner)
            | Type::Pointer(inner) | Type::Array(inner, _)
            | Type::BitField(inner, _) | Type::MemberAligned(inner, _)
            | Type::AggregateAligned(inner, _) => Self::contains_declaration_definition(inner),
            Type::Function { result, params }
            | Type::VariadicFunction { result, params } => {
                Self::contains_declaration_definition(result)
                    || params.iter().any(Self::contains_declaration_definition)
            }
            Type::UnprototypedFunction { result } =>
                Self::contains_declaration_definition(result),
            _ => false,
        }
    }

    /// Mark a common specifier that needs one shared semantic resolution.
    fn wrap_declaration_base(&mut self, base: Type) -> Type {
        if !Self::contains_declaration_definition(&base) {
            return base;
        }
        let group = self.next_declaration_group;
        self.next_declaration_group += 1;
        Type::DeclarationGroup { group, ty: Box::new(base) }
    }

    /// Drop a group marker for a single-declarator declaration, keeping the
    /// existing AST shape when no declarator sharing is needed.
    fn unwrap_declaration_group(ty: Type) -> Type {
        match ty {
            Type::DeclarationGroup { ty, .. } => *ty,
            Type::Pointer(inner) =>
                Type::Pointer(Box::new(Self::unwrap_declaration_group(*inner))),
            Type::Qualified(inner, qualifiers) =>
                Type::Qualified(Box::new(Self::unwrap_declaration_group(*inner)), qualifiers),
            Type::Array(inner, bound) =>
                Type::Array(Box::new(Self::unwrap_declaration_group(*inner)), bound),
            Type::Function { result, params } => Type::Function {
                result: Box::new(Self::unwrap_declaration_group(*result)), params,
            },
            Type::VariadicFunction { result, params } => Type::VariadicFunction {
                result: Box::new(Self::unwrap_declaration_group(*result)), params,
            },
            Type::UnprototypedFunction { result } => Type::UnprototypedFunction {
                result: Box::new(Self::unwrap_declaration_group(*result)),
            },
            Type::MemberAligned(inner, alignment) =>
                Type::MemberAligned(Box::new(Self::unwrap_declaration_group(*inner)), alignment),
            Type::BitField(inner, width) =>
                Type::BitField(Box::new(Self::unwrap_declaration_group(*inner)), width),
            other => other,
        }
    }

    fn parse_decl(&mut self, is_typedef: bool) -> Result<Decl, Diagnostic> {
        let mut declarations = self.parse_decl_group(is_typedef)?;
        if declarations.len() != 1 {
            return Err(Diagnostic::coded(
                declarations[1].name_span.unwrap_or(declarations[1].span),
                DiagnosticCode::SyntaxInvalidDeclaration,
                "multiple declarators are supported only inside a block",
            ));
        }
        Ok(declarations.pop().expect("nonempty declaration group"))
    }

    /// ISO C declarations share one type specifier and storage class, but
    /// each comma-separated declarator has its *own* pointer/array shape and
    /// initializer. Register every name before its own initializer; this
    /// preserves typedef shadowing and ordinary C declaration scope.
    /// Callers inside blocks flatten these into statements in the same scope.
    fn parse_decl_group(&mut self, is_typedef: bool) -> Result<Vec<Decl>, Diagnostic> {
        let mut prefix_attributes = SymbolAttributes::default();
        self.parse_local_prefix_attributes(&mut prefix_attributes)?;
        let storage_span = self.peek()?.map_or(self.eof_span(), |t| t.span);
        let storage = match self.peek()?.map(|t| t.text).as_deref() {
            Some("static") => { self.take()?; StorageClass::Static },
            Some("extern") => { self.take()?; StorageClass::Extern },
            Some("register") => { self.take()?; StorageClass::Register },
            _ => StorageClass::Default,
        };
        if is_typedef && storage != StorageClass::Default {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "typedef cannot combine with storage class"));
        }
        self.parse_local_prefix_attributes(&mut prefix_attributes)?;
        // GNU __auto_type has one bare declarator and an initializer.
        // Its identifier is not in scope until after that initializer.
        if self.peek()?.is_some_and(|t| t.text.as_ref()=="__auto_type") {
            let marker=self.take()?.expect("peeked __auto_type");
            self.require_gnu(marker.span,"__auto_type")?;
            if is_typedef || !matches!(storage,StorageClass::Default|StorageClass::Register|StorageClass::Static) {
                return Err(Diagnostic::coded(marker.span,DiagnosticCode::SyntaxInvalidDeclaration,
                    "invalid storage class for __auto_type"));
            }
            let (name,mut ty,nested,name_span)=self.parse_declarator_shape(false)?.finish(Type::AutoType);
            self.parse_local_declarator_attributes(&mut ty, &mut prefix_attributes)?;
            if name.is_empty() || ty!=Type::AutoType || nested.is_some() {
                return Err(Diagnostic::coded(marker.span,DiagnosticCode::SyntaxInvalidDeclaration,
                    "__auto_type requires a single bare identifier"));
            }
            self.expect("=")?;
            let init=Some(self.parse_initializer()?);
            let end=self.expect(";")?.span.hi;
            self.scopes.declare(&name,Binding::Ordinary);
            return Ok(vec![Decl{symbol_attributes: prefix_attributes,storage,is_inline:false,name,name_span,ty,implicit_int:false,asm_label:None,init,
                span:Span{lo:marker.span.lo,hi:end}}]);
        }
        let (base, start) = self.parse_type()?
            .ok_or_else(|| Diagnostic::new(self.eof_span(), "expected type"))?;
        let base = self.wrap_declaration_base(base);
        self.parse_local_prefix_attributes(&mut prefix_attributes)?;
        let mut declarations = Vec::new();
        loop {
            let (name, mut ty, _, name_span) =
                self.parse_declarator_shape(false)?.finish(base.clone());
            let mut declaration_attributes = prefix_attributes;
            self.parse_local_declarator_attributes(&mut ty, &mut declaration_attributes)?;
            self.scopes.declare(&name,
                if is_typedef { Binding::Typedef } else { Binding::Ordinary });
            let initializer_operator = self.peek()?.filter(|t| t.text.as_ref() == "=").map(|t| t.span);
            let init = if initializer_operator.is_some() {
                self.take()?;
                Some(self.parse_initializer()?)
            } else {
                None
            };
            if is_typedef {
                if let Some(span) = initializer_operator {
                    return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxInvalidDeclaration,
                        "typedef cannot have an initializer"));
                }
            }
            declarations.push(Decl { symbol_attributes: declaration_attributes,
                is_inline: false,
                storage, name, name_span, ty, implicit_int: false, asm_label: None, init,
                span: Span { lo: start, hi: start },
            });
            if self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                self.take()?;
                continue;
            }
            let end = self.expect(";")?.span.hi;
            for declaration in &mut declarations {
                declaration.span.hi = end;
            }
            if declarations.len() == 1 {
                let ty = std::mem::replace(&mut declarations[0].ty, Type::Void);
                declarations[0].ty = Self::unwrap_declaration_group(ty);
            }
            return Ok(declarations);
        }
    }

    /// Block-scope declarations that open with a struct/union/enum specifier
    /// share one tag type, but each comma-separated declarator binds its own
    /// pointer/array shape, scope entry and initializer exactly like
    /// parse_decl_group. Callers inside blocks flatten the group into the
    /// enclosing block's statements; statement positions keep the
    /// single-declarator rule through parse_single_tag_or_decl.
    fn parse_tag_or_decl(&mut self) -> Result<Vec<Stmt>, Diagnostic> {
        let (base, start) = self.parse_type()?
            .ok_or_else(|| Diagnostic::new(self.eof_span(), "expected tag type"))?;
        let mut prefix_attributes = SymbolAttributes::default();
        self.parse_local_prefix_attributes(&mut prefix_attributes)?;
        if self.peek()?.is_some_and(|t| t.text.as_ref() == ";") {
            self.take()?;
            return Ok(vec![Stmt::Tag(base)]);
        }
        let base = self.wrap_declaration_base(base);
        let mut statements = Vec::new();
        loop {
            let (name, mut ty, _, name_span) = self.parse_declarator_shape(false)?.finish(base.clone());
            let mut declaration_attributes = prefix_attributes;
            self.parse_local_declarator_attributes(&mut ty, &mut declaration_attributes)?;
            // Each name enters scope before its own initializer, so a later
            // declarator may initialize from an earlier one in the group.
            self.scopes.declare(&name, Binding::Ordinary);
            let init = if self.peek()?.is_some_and(|t| t.text.as_ref() == "=") {
                self.take()?;
                Some(self.parse_initializer()?)
            } else { None };
            statements.push(Stmt::Decl(Decl { symbol_attributes: declaration_attributes,
                is_inline: false,
                storage: StorageClass::Default, name, name_span, ty, implicit_int: false, asm_label: None, init,
                span: Span { lo: start, hi: start },
            }));
            if self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                self.take()?;
                continue;
            }
            let end = self.expect(";")?.span.hi;
            for statement in &mut statements {
                if let Stmt::Decl(declaration) = statement {
                    declaration.span.hi = end;
                }
            }
            if statements.len() == 1 {
                if let Stmt::Decl(declaration) = &mut statements[0] {
                    let ty = std::mem::replace(&mut declaration.ty, Type::Void);
                    declaration.ty = Self::unwrap_declaration_group(ty);
                }
            }
            return Ok(statements);
        }
    }

    /// Statement-position tag declarations keep the single-declarator rule
    /// that parse_decl enforces for every other specifier; only block items
    /// and for-initializers carry a whole comma-separated group.
    fn parse_single_tag_or_decl(&mut self) -> Result<Stmt, Diagnostic> {
        let mut statements = self.parse_tag_or_decl()?;
        if statements.len() != 1 {
            let span = match &statements[1] {
                Stmt::Decl(declaration) => declaration.name_span.unwrap_or(declaration.span),
                // A tag-only declaration returns before the group loop.
                _ => unreachable!("tag-only declaration in a multi-statement group"),
            };
            return Err(Diagnostic::coded(span,
                DiagnosticCode::SyntaxInvalidDeclaration,
                "multiple declarators are supported only inside a block"));
        }
        Ok(statements.pop().expect("nonempty tag declaration group"))
    }

    /// GNU basic asm is a *statement*, not a declaration-level symbol alias.
    /// Preserve the decoded template exactly, including adjacent C strings.
    /// Extended-asm operands and asm goto are not silently accepted.
    /// Parse a positional or [named] GNU operand without decoding its asm body.
    fn parse_asm_operand(&mut self) -> Result<AsmOperand, Diagnostic> {
        let operand_name=if self.peek()?.is_some_and(|t| t.text.as_ref()=="[") {
            self.expect("[")?;
            let token=self.take()?.ok_or_else(||Diagnostic::new(
                self.eof_span(),"expected GNU asm operand name"))?;
            if token.kind!=TokenKind::Identifier {
                return Err(Diagnostic::new(token.span,"GNU asm operand name must be an identifier"));
            }
            let name=token.text.to_string();
            self.expect("]")?;
            Some(name)
        } else { None };
        let token=self.take()?.ok_or_else(||Diagnostic::new(
            self.eof_span(),"expected asm constraint string"))?;
        if token.kind!=TokenKind::String {
            return Err(Diagnostic::new(token.span,"asm constraint must be a string literal"));
        }
        let bytes=crate::string_literal::decode_narrow_string(token.text.as_ref())
            .map_err(|reason|Diagnostic::new(token.span,reason))?;
        let name=String::from_utf8(bytes[..bytes.len()-1].to_vec())
            .map_err(|_|Diagnostic::new(token.span,"asm constraint must be UTF-8"))?;
        if name.contains('\0') {
            return Err(Diagnostic::new(token.span,"asm constraint contains NUL"));
        }
        self.expect("(")?;
        let expr=self.parse_assign()?;
        let end=self.expect(")")?;
        Ok(AsmOperand {name:operand_name,constraint:name,expr,span:Span{
            lo:token.span.lo,hi:end.span.hi,
        }})
    }

    fn parse_basic_asm_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        let keyword = self.take()?.expect("peeked basic asm keyword");
        // GNU basic asm is implicitly volatile. Accept the explicit synonym
        // while retaining just the template until the effect IR is implemented.
        if self.peek()?.is_some_and(|token| matches!(
            token.text.as_ref(), "volatile" | "__volatile" | "__volatile__"
        )) {
            self.take()?;
        }
        self.expect("(")?;
        let mut bytes = Vec::new();
        let mut fragments = 0usize;
        while self.peek()?.is_some_and(|token| token.kind == TokenKind::String) {
            let token = self.take()?.expect("peeked basic asm string");
            let decoded = crate::string_literal::decode_narrow_string(token.text.as_ref())
                .map_err(|reason| Diagnostic::new(token.span, reason))?;
            bytes.extend_from_slice(&decoded[..decoded.len()-1]);
            if bytes.len() > 16384 {
                return Err(Diagnostic::new(token.span, "basic asm template exceeds 16KiB"));
            }
            fragments += 1;
        }
        if fragments == 0 {
            return Err(Diagnostic::new(keyword.span,
                "basic asm requires a literal string template"));
        }
        // A NUL inside source text would truncate assembler input.
        if bytes.contains(&0) {
            return Err(Diagnostic::new(keyword.span, "basic asm template contains NUL"));
        }
        let template = String::from_utf8(bytes).map_err(|_| Diagnostic::new(
            keyword.span, "basic asm template must be UTF-8"))?;
        // GCC extended asm has three colon-separated operand/clobber
        // sections. Only the no-output/no-input subset is admitted here.
        // Each empty section is still explicitly required; the syntax
        // cannot silently reinterpret an operand expression as a clobber.
        let extended=self.peek()?.is_some_and(|t|t.text.as_ref()==":");
        let mut outputs=Vec::new();
        let mut inputs=Vec::new();
        let mut clobbers=Vec::new();
        if extended {
            self.expect(":")?;
            if self.peek()?.is_some_and(|t|t.kind==TokenKind::String || t.text.as_ref()=="[") {
                // Parse all syntactic output operands; the semantic checker
                // (not this parser) establishes whether the target supports
                // the resulting GP/memory multi-output constraint contract.
                loop {
                    outputs.push(self.parse_asm_operand()?);
                    if !self.peek()?.is_some_and(|t|t.text.as_ref()==",") {
                        break;
                    }
                    self.take()?;
                    if !self.peek()?.is_some_and(|t|
                        t.kind==TokenKind::String || t.text.as_ref()=="[")
                    {
                        return Err(Diagnostic::new(self.eof_span(),
                            "GNU asm output list requires operand after comma"));
                    }
                }
            }
            self.expect(":")?;
            if self.peek()?.is_some_and(|t|t.kind==TokenKind::String || t.text.as_ref()=="[") {
                // Parse all syntactic input operands; the semantic checker
                // (not this parser) establishes whether the target supports
                // the resulting operand count and constraint contract.
                loop {
                    inputs.push(self.parse_asm_operand()?);
                    if !self.peek()?.is_some_and(|t|t.text.as_ref()==",") {
                        break;
                    }
                    self.take()?;
                    if !self.peek()?.is_some_and(|t|t.kind==TokenKind::String || t.text.as_ref()=="[") {
                        return Err(Diagnostic::new(self.eof_span(),
                            "GNU asm input list requires operand after comma"));
                    }
                }
            }
            if self.peek()?.is_some_and(|t|t.text.as_ref()==":") {
                self.expect(":")?;
            } else if !self.peek()?.is_some_and(|t|t.text.as_ref()==")") {
                return Err(Diagnostic::new(self.eof_span(),"expected asm clobber ':' or ')'"));
            }
            if self.peek()?.is_some_and(|t|t.kind==TokenKind::String) {
                loop {
                    let token=self.take()?.expect("peeked asm clobber string");
                    let bytes=crate::string_literal::decode_narrow_string(token.text.as_ref())
                        .map_err(|reason|Diagnostic::new(token.span,reason))?;
                    if bytes[..bytes.len()-1].contains(&0) {
                        return Err(Diagnostic::new(token.span,"asm clobber contains NUL"));
                    }
                    let name=String::from_utf8(bytes[..bytes.len()-1].to_vec())
                        .map_err(|_|Diagnostic::new(token.span,"asm clobber must be UTF-8"))?;
                    clobbers.push(name);
                    if clobbers.len()>32 {
                        return Err(Diagnostic::new(token.span,"too many asm clobbers"));
                    }
                    if !self.peek()?.is_some_and(|t|t.text.as_ref()==",") {
                        break;
                    }
                    self.take()?;
                    if !self.peek()?.is_some_and(|t|t.kind==TokenKind::String) {
                        return Err(Diagnostic::new(token.span,"asm clobber list expects string after comma"));
                    }
                }
            }
        }
        self.expect(")")?;
        let semi = self.expect(";")?;
        let span=Span {lo:keyword.span.lo,hi:semi.span.hi};
        if extended {
            Ok(Stmt::ExtendedAsm {template,outputs,inputs,clobbers,span})
        } else {
            Ok(Stmt::BasicAsm {template,span})
        }
    }

    /// Parse the case endpoints without retaining expression temporaries in
    /// every recursive statement frame.
    #[inline(never)]
    fn parse_case_label(&mut self) -> Result<(Expr, Option<Box<Expr>>), Diagnostic> {
        self.take()?;
        let value = self.parse_conditional()?;
        let high = if self.peek()?.is_some_and(|token| token.text.as_ref() == "...") {
            let dots = self.take()?.expect("peeked case range");
            self.require_gnu(dots.span, "case range")?;
            Some(Box::new(self.parse_conditional()?))
        } else {
            None
        };
        self.expect(":")?;
        Ok((value, high))
    }

    fn parse_stmt(&mut self) -> Result<Stmt, Diagnostic> {
        self.enter_recursion_weighted("statement", STATEMENT_RECURSION_COST)?;
        let result = self.parse_stmt_inner();
        self.recursion_depth -= STATEMENT_RECURSION_COST;
        result
    }

    fn parse_stmt_inner(&mut self) -> Result<Stmt, Diagnostic> {
        let token = self.peek()?.ok_or_else(|| Diagnostic::new(self.eof_span(), "expected statement"))?;
        match token.text.as_ref() {
            "{" => Ok(self.parse_block()?.0),
            "asm" | "__asm" | "__asm__"
                if token.text.as_ref() != "asm"
                    || self.is_keyword("asm")
                    || self.extension_scope
                    || self.followed_by("(")? => {
                self.require_gnu(token.span,"asm")?;
                self.parse_basic_asm_stmt()
            },
            ";" => { self.take()?; Ok(Stmt::Expr(None)) },
            "goto" => {
                self.take()?;
                let target = self.take()?.ok_or_else(||
                    Diagnostic::new(self.eof_span(), "goto requires a label identifier"))?;
                if !self.is_identifier(&target) {
                    return Err(Diagnostic::new(target.span, "goto requires a label identifier"));
                }
                self.expect(";")?;
                Ok(Stmt::Goto { target: target.text.to_string(), span: target.span })
            }
            // Clang-compatible C/C++ statement attribute. C99 has no
            // standard musttail keyword; parse the explicit qualified
            // spelling and retain it as an AST obligation.
            "[" => {
                let start=self.take()?.expect("attribute bracket was peeked").span;
                self.expect("[")?;
                let namespace=self.take()?.ok_or_else(||
                    Diagnostic::new(start,"musttail attribute requires clang namespace"))?;
                if namespace.text.as_ref()!="clang" {
                    return Err(Diagnostic::new(start,
                        "unsupported statement attribute namespace (expected clang::musttail)"));
                }
                self.expect(":")?;
                self.expect(":")?;
                self.expect("musttail")?;
                self.expect("]")?;
                self.expect("]")?;
                self.expect("return")?;
                if self.peek()?.is_some_and(|t|t.text.as_ref()==";") {
                    return Err(Diagnostic::new(start,
                        "clang::musttail return requires a call expression"));
                }
                let value=self.parse_expr()?;
                self.expect(";")?;
                Ok(Stmt::MustTailReturn(value))
            }
            "return" => {
                self.take()?;
                let value = if self.peek()?.is_some_and(|t| t.text.as_ref() == ";") { None } else { Some(self.parse_expr()?) };
                self.expect(";")?;
                Ok(Stmt::Return(value))
            }
            "if" => self.parse_if_statement(),
            "switch" => self.parse_switch_statement(),
            "case" => {
                let (value, high) = self.parse_case_label()?;
                Ok(Stmt::Case { value, high, body: Box::new(self.parse_stmt()?) })
            }
            "default" => {
                self.take()?;
                self.expect(":")?;
                Ok(Stmt::Default(Box::new(self.parse_stmt()?)))
            }
            "while" => self.parse_while_statement(),
            "for" => self.parse_for_statement(),
            "do" => self.parse_do_statement(),
            "break" => { self.take()?; self.expect(";")?; Ok(Stmt::Break) }
            "continue" => { self.take()?; self.expect(";")?; Ok(Stmt::Continue) }
            "_Static_assert" => self.parse_static_assert().map(Stmt::StaticAssert),
            "typedef" => { self.take()?; self.parse_declaration_statement(true) },
            "static" | "extern" | "register" | "__auto_type" | "typeof" | "__typeof" | "__typeof__"
                if token.text.as_ref() != "typeof"
                    || self.is_keyword("typeof")
                    || self.extension_scope => self.parse_declaration_statement(false),
            "struct" | "union" | "enum" => self.parse_single_tag_or_decl(),
            "int" | "_Bool" | "char" | "short" | "long" | "_Float128" | "float" | "double" | "void" | "unsigned" | "signed"
                | "const" | "volatile" | "restrict" | "__restrict" | "__restrict__" => self.parse_declaration_statement(false),
            _ if self.is_identifier(&token) && self.followed_by_colon()? => {
                let name = self.take()?.expect("peeked label");
                self.expect(":")?;
                // ISO C99 permits labels on statements, not declarations.
                let next = self.peek()?;
                if next.is_some_and(|token| self.is_declaration_start(&token))
                    && !self.followed_by_colon()? {
                    return Err(Diagnostic::new(name.span, "C99 label must precede a statement, not a declaration"));
                }
                Ok(Stmt::Label { name: name.text.to_string(), span: name.span,
                    body: Box::new(self.parse_stmt()?) })
            }
            _ if token.kind == TokenKind::TypedefName => self.parse_declaration_statement(false),
            _ => { let expr = self.parse_expr()?; self.expect(";")?; Ok(Stmt::Expr(Some(expr))) }
        }
    }

    /// Parse a C11 static assertion declaration, including its semicolon.
    #[inline(never)]
    fn parse_static_assert(&mut self) -> Result<StaticAssert, Diagnostic> {
        let keyword = self.take()?.expect("peeked _Static_assert");
        self.expect("(")?;
        let condition = self.parse_conditional()?;
        self.expect(",")?;
        let first = self.take()?.ok_or_else(|| Diagnostic::coded(
            self.eof_span(), DiagnosticCode::SyntaxExpectedToken,
            "expected string literal in _Static_assert"))?;
        if first.kind != TokenKind::String {
            return Err(Diagnostic::coded(first.span, DiagnosticCode::SyntaxExpectedToken,
                "_Static_assert requires a string literal message"));
        }
        let mut message = crate::string_literal::decode_narrow_string(first.text.as_ref())
            .map_err(|reason| Diagnostic::coded(
                first.span, DiagnosticCode::LexicalInvalidCharacter, reason))?;
        message.pop();
        while matches!(self.peek()?, Some(next) if next.kind == TokenKind::String) {
            let next = self.take()?.expect("peeked string token");
            let mut fragment = crate::string_literal::decode_narrow_string(next.text.as_ref())
                .map_err(|reason| Diagnostic::coded(
                    next.span, DiagnosticCode::LexicalInvalidCharacter, reason))?;
            fragment.pop();
            message.extend(fragment);
        }
        self.expect(")")?;
        let end = self.expect(";")?.span.hi;
        Ok(StaticAssert {
            condition,
            message,
            span: Span { lo: keyword.span.lo, hi: end },
        })
    }

    /// Keep the large declaration/initializer temporaries out of all other
    /// recursive statement frames.
    #[inline(never)]
    fn parse_for_statement(&mut self) -> Result<Stmt, Diagnostic> {
        self.take()?;
        self.expect("(")?;
        // A for-initializer declaration has its own scope, including
        // typedef classification. Restore it even on syntax errors.
        self.scopes.enter();
        let parsed = (|| {
            let init = if self.peek()?.is_some_and(|t| t.text.as_ref() == ";") {
                self.take()?;
                None
            } else {
                let token = self.peek()?.expect("for initializer token");
                let stmt = if token.text.as_ref() == "typedef" {
                    self.take()?;
                    let mut declarations = self.parse_decl_group(true)?;
                    if declarations.len() != 1 {
                        let span = declarations[1].name_span.unwrap_or(declarations[1].span);
                        return Err(Diagnostic::coded(
                            span,
                            DiagnosticCode::SyntaxInvalidDeclaration,
                            "for-loop initializer declaration cannot be a typedef",
                        ));
                    }
                    Stmt::Typedef(declarations.pop().expect("nonempty typedef declaration"))
                } else if matches!(token.text.as_ref(), "struct" | "union" | "enum") {
                    let mut declarations = Vec::new();
                    let mut tag_only = None;
                    for statement in self.parse_tag_or_decl()? {
                        match statement {
                            Stmt::Decl(decl) => declarations.push(decl),
                            other => tag_only = Some(other),
                        }
                    }
                    if let Some(tag) = tag_only {
                        tag
                    } else {
                        Self::for_declaration_statement(declarations)
                    }
                } else if self.is_declaration_start(&token)
                    && token.text.as_ref() != "_Static_assert"
                {
                    Self::for_declaration_statement(self.parse_decl_group(false)?)
                } else {
                    let expr = self.parse_expr()?;
                    self.expect(";")?;
                    Stmt::Expr(Some(expr))
                };
                Some(Box::new(stmt))
            };
            let cond = if self.peek()?.is_some_and(|t| t.text.as_ref() == ";") {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(";")?;
            let step = if self.peek()?.is_some_and(|t| t.text.as_ref() == ")") {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(")")?;
            let body = Box::new(self.parse_stmt()?);
            Ok(Stmt::For { init, cond, step, body })
        })();
        self.scopes.leave();
        parsed
    
    }

    fn for_declaration_statement(mut declarations: Vec<Decl>) -> Stmt {
        if declarations.len() == 1 {
            Stmt::Decl(declarations.pop().expect("nonempty for declaration"))
        } else {
            Stmt::DeclGroup(declarations)
        }
    }

    #[inline(never)]
    fn parse_if_statement(&mut self) -> Result<Stmt, Diagnostic> {
        self.take()?; self.expect("(")?;
        let cond = self.parse_expr()?;
        self.expect(")")?;
        let then = Box::new(self.parse_stmt()?);
        let otherwise = if self.peek()?.is_some_and(|t| t.text.as_ref() == "else") {
            self.take()?; Some(Box::new(self.parse_stmt()?))
        } else { None };
        Ok(Stmt::If { cond, then, otherwise })
    
    }

    #[inline(never)]
    fn parse_switch_statement(&mut self) -> Result<Stmt, Diagnostic> {
        self.take()?; self.expect("(")?;
        let control = self.parse_expr()?;
        self.expect(")")?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::Switch { control, body })
    
    }

    #[inline(never)]
    fn parse_while_statement(&mut self) -> Result<Stmt, Diagnostic> {
        self.take()?; self.expect("(")?;
        let cond = self.parse_expr()?;
        self.expect(")")?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::While { cond, body })
    
    }

    #[inline(never)]
    fn parse_do_statement(&mut self) -> Result<Stmt, Diagnostic> {
        self.take()?;
        let body = Box::new(self.parse_stmt()?);
        self.expect("while")?;
        self.expect("(")?;
        let cond = self.parse_expr()?;
        self.expect(")")?;
        self.expect(";")?;
        Ok(Stmt::DoWhile { body, cond })
    
    }

    #[inline(never)]
    fn parse_declaration_statement(&mut self, typedef: bool) -> Result<Stmt, Diagnostic> {
        let declaration = self.parse_decl(typedef)?;
        Ok(if typedef { Stmt::Typedef(declaration) } else { Stmt::Decl(declaration) })
    }

    fn parse_block(&mut self) -> Result<(Stmt, usize), Diagnostic> {
        self.expect("{")?;
        self.scopes.enter();
        // Restore the scope even when parsing fails. This keeps typedef
        // classification from leaking from an incomplete nested block.
        let parsed = (|| {
            let mut statements = Vec::new();
            loop {
                let Some(token) = self.peek()? else {
                    return Err(Diagnostic::new(
                        self.eof_span(),
                        "unterminated function body",
                    ));
                };
                if token.text.as_ref() == "}" {
                    let end = self.take()?.expect("peeked token").span.hi;
                    return Ok((Stmt::Block(statements), end));
                }
                let recovery = self.block_recovery_budget != 0;
                let saved = recovery.then(|| self.scopes.clone());
                let count = statements.len();
                let depth = self.brace_depth;
                let result = if token.text.as_ref()=="__extension__" {
                    self.take()?;
                    self.in_extension(|p|p.parse_block_item(&mut statements))
                } else {
                    self.parse_block_item(&mut statements)
                };
                if let Err(error) = result {
                    if !recovery { return Err(error); }
                    self.scopes = saved.expect("recovery scope snapshot");
                    statements.truncate(count);
                    if self.block_errors.len() >= self.block_recovery_budget {
                        return Err(error);
                    }
                    if self.block_errors.len() + 1 >= self.block_recovery_budget {
                        return Err(error);
                    }
                    self.block_errors.push(error);
                    self.synchronize_block_item(depth)?;
                }
            }
        })();
        self.scopes.leave();
        parsed
    }

    /// Consume a damaged block item to a semicolon at the original brace
    /// depth, or leave the enclosing closing brace for parse_block.
    fn synchronize_block_item(&mut self, depth: usize) -> Result<(), Diagnostic> {
        loop {
            let token = match self.peek() {
                Ok(Some(token)) => token,
                Ok(None) => return Ok(()),
                Err(_) => continue,
            };
            if self.brace_depth <= depth && token.text.as_ref() == "}" {
                return Ok(());
            }
            let token = self.take()?.expect("peeked recovery token");
            if self.brace_depth <= depth && matches!(token.text.as_ref(), ";" | "}") {
                return Ok(());
            }
        }
    }

    fn parse_block_item(&mut self, statements:&mut Vec<Stmt>)->Result<(),Diagnostic> {
        let token=self.peek()?.ok_or_else(||Diagnostic::new(self.eof_span(),"expected block item"))?;
        // A declaration-list is one C block item, not a nested
        // scope. Flatten its individual checked declarations into
        // this same block so later statements can use every name.
        if matches!(token.text.as_ref(), "struct" | "union" | "enum") {
            statements.extend(self.parse_tag_or_decl()?);
            return Ok(());
        }
        if token.text.as_ref() == "_Static_assert" {
            statements.push(Stmt::StaticAssert(self.parse_static_assert()?));
            return Ok(());
        }
        let declaration = if token.text.as_ref() == "typedef" {
            self.take()?;
            Some(true)
        } else if self.is_declaration_start(&token) && !self.followed_by_colon()? {
            Some(false)
        } else {
            None
        };
        if let Some(is_typedef) = declaration {
            for decl in self.parse_decl_group(is_typedef)? {
                statements.push(if is_typedef { Stmt::Typedef(decl) }
                    else { Stmt::Decl(decl) });
            }
        } else {
            statements.push(self.parse_stmt()?);
        }
        Ok(())
    }

    fn parse_type(&mut self) -> Result<Option<(Type, usize)>, Diagnostic> {
        let Some(first) = self.peek()? else {
            return Ok(None);
        };
        let mut qualifiers = self.parse_qualifiers()?;
        let token = self.peek()?.ok_or_else(|| Diagnostic::new(
            first.span, "type qualifier requires a type specifier"
        ))?;
        let ty = match token.text.as_ref() {
            "typeof" | "__typeof" | "__typeof__"
                if token.text.as_ref() != "typeof"
                    || token.kind != TokenKind::TypedefName => {
                self.take()?;
                self.require_gnu(token.span,"typeof")?;
                self.expect("(")?;
                let type_name=self.peek()?.is_some_and(|t| self.is_type_start(&t));
                let ty=if type_name {
                    let (base,_)=self.parse_type()?.ok_or_else(||
                        Diagnostic::new(token.span,"expected typeof type name"))?;
                    let (name,inner,_,_)=self.parse_declarator_shape(true)?.finish(base);
                    if !name.is_empty() {
                        return Err(Diagnostic::new(token.span,"typeof requires an abstract type name"));
                    }
                    Type::TypeOfType(Box::new(inner))
                } else {
                    Type::TypeOfExpr(Box::new(self.parse_expr()?))
                };
                self.expect(")")?;
                ty
            }
            "_Atomic" => {
                // C11 _Atomic(type-name) is a type specifier, not a qualifier.
                // Retain it in the AST so semantic analysis cannot mistake
                // these accesses for ordinary memory operations.
                self.take()?;
                self.expect("(")?;
                let (base, _) = self.parse_type()?.ok_or_else(|| {
                    Diagnostic::coded(self.eof_span(),
                        DiagnosticCode::SyntaxInvalidDeclaration,
                        "expected type name in _Atomic(...)")
                })?;
                let (name, inner, nested, _) =
                    self.parse_declarator_shape(true)?.finish(base);
                if !name.is_empty() || nested.is_some() {
                    return Err(Diagnostic::coded(token.span,
                        DiagnosticCode::SyntaxInvalidDeclaration,
                        "_Atomic(...) requires a type name"));
                }
                self.expect(")")?;
                Type::Atomic(Box::new(inner))
            }
            "enum" => {
                self.take()?;
                let tag = self.peek()?.filter(|t| self.is_identifier(t))
                    .map(|t| t.text.to_string());
                if tag.is_some() { self.take()?; }
                if !self.peek()?.is_some_and(|t| t.text.as_ref() == "{") {
                    let tag = tag.ok_or_else(|| Diagnostic::new(token.span,
                        "anonymous enum requires enumerators"))?;
                    let mut ty = Type::TagRef(TagKind::Enum, tag);
                    let trailing = self.parse_qualifiers()?;
                    qualifiers.is_const |= trailing.is_const;
                    qualifiers.is_volatile |= trailing.is_volatile;
                    qualifiers.is_restrict |= trailing.is_restrict;
                    qualifiers.is_atomic |= trailing.is_atomic;
                    if qualifiers.any() { ty = Type::Qualified(Box::new(ty), qualifiers); }
                    return Ok(Some((ty, first.span.lo)));
                }
                self.take()?;
                if self.peek()?.is_some_and(|t| t.text.as_ref() == "}") {
                    return Err(Diagnostic::new(token.span, "empty enums are unsupported"));
                }
                let mut enumerators = Vec::new();
                loop {
                    let name = self.take()?.ok_or_else(||
                        Diagnostic::new(self.eof_span(), "unterminated enum definition"))?;
                    if !self.is_identifier(&name) {
                        return Err(Diagnostic::new(name.span, "expected enumerator name"));
                    }
                    let value = if self.peek()?.is_some_and(|t| t.text.as_ref() == "=") {
                        self.take()?;
                        Some(self.parse_assign()?)
                    } else { None };
                    enumerators.push((name.text.to_string(), value));
                    if !self.peek()?.is_some_and(|t| t.text.as_ref() == ",") { break; }
                    self.take()?;
                    if self.peek()?.is_some_and(|t| t.text.as_ref() == "}") { break; }
                }
                self.expect("}")?;
                Type::Enum { tag, enumerators }
            }
            "struct" | "union" => {
                let is_union = token.text.as_ref() == "union";
                self.take()?;
                let mut alignments = Vec::new();
                while self.peek()?.is_some_and(|t|
                    matches!(t.text.as_ref(), "__attribute__" | "__attribute")) {
                    self.parse_gnu_attributes(None, None, Some(&mut alignments), None, false, None)?;
                }
                let tag = self.peek()?.filter(|t| self.is_identifier(t))
                    .map(|t| t.text.to_string());
                if tag.is_some() { self.take()?; }
                if !self.peek()?.is_some_and(|t| t.text.as_ref() == "{") {
                    if !alignments.is_empty() {
                        return Err(Diagnostic::new(token.span,
                            "alignment on an incomplete aggregate declaration requires layout support"));
                    }
                    let tag = tag.ok_or_else(|| Diagnostic::new(token.span,
                        "anonymous struct or union requires a member definition"))?;
                    let kind = if is_union { TagKind::Union } else { TagKind::Struct };
                    let mut ty = Type::TagRef(kind, tag);
                    let trailing = self.parse_qualifiers()?;
                    qualifiers.is_const |= trailing.is_const;
                    qualifiers.is_volatile |= trailing.is_volatile;
                    qualifiers.is_restrict |= trailing.is_restrict;
                    qualifiers.is_atomic |= trailing.is_atomic;
                    if qualifiers.any() { ty = Type::Qualified(Box::new(ty), qualifiers); }
                    return Ok(Some((ty, first.span.lo)));
                }
                self.take()?;
                let mut members = Vec::new();
                while !self.peek()?.is_some_and(|t| t.text.as_ref() == "}") {
                    let marked=self.peek()?.is_some_and(|t|t.text.as_ref()=="__extension__");
                    if marked {self.take()?;}
                    let mut parse_member=|p:&mut Self|->Result<(),Diagnostic>{
                    let (base, start) = p.parse_type()?.ok_or_else(||
                        Diagnostic::new(p.eof_span(), "unterminated struct definition"))?;
                    let base = p.wrap_declaration_base(base);
                    // A C struct/union member declaration has a *shared* base
                    // specifier but independently bound pointer/array declarators:
                    //   intmax_t quot, rem;   int *p, a[3];
                    // Preserve their source order for checked layout. Each
                    // member is parsed and checked; no implicit initializer,
                    // named function member or unsupported bit-field admitted.
                    let first = members.len();
                    loop {
                        let unnamed_bitfield = p.peek()?.is_some_and(|t| t.text.as_ref() == ":");
                        let (name, ty, params, name_span) =
                            if unnamed_bitfield {
                                (String::new(), base.clone(), None, None)
                            } else {
                                p.parse_declarator_shape(false)?.finish(base.clone())
                            };
                        if params.is_some() || matches!(ty, Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. }) {
                            return Err(Diagnostic::new(Span { lo: start, hi: start },
                                "struct member cannot have function type"));
                        }
                        let ty = if p.peek()?.is_some_and(|t| t.text.as_ref() == ":") {
                            p.take()?;
                            let width = p.parse_assign()?;
                            Type::BitField(Box::new(ty), Box::new(width))
                        } else {
                            ty
                        };
                        let ty = if p.peek()?.is_some_and(|t|
                            matches!(t.text.as_ref(), "__attribute__" | "__attribute")) {
                            // Field alignment affects layout, so retain the
                            // request until target-aware semantic checking.
                            let attr_marker=p.take()?.expect("peeked member attribute");
                            p.require_gnu(attr_marker.span,"__attribute__")?;
                            p.expect("(")?;
                            p.expect("(")?;
                            let attr = p.take()?.ok_or_else(||
                                Diagnostic::new(p.eof_span(), "expected member attribute"))?;
                            if gnu_attribute_spelling(attr.text.as_ref()) != "aligned" {
                                return Err(Diagnostic::new(attr.span,
                                    "unsupported GNU member attribute"));
                            }
                            let alignment=p.parse_gnu_alignment(attr.span)?;
                            p.expect(")")?;
                            p.expect(")")?;
                            Type::MemberAligned(Box::new(ty), alignment)
                        } else { ty };
                        members.push(Decl { symbol_attributes: SymbolAttributes::default(),
                            is_inline: false,
                            storage: StorageClass::Default, name, name_span, ty,
                            implicit_int: false,
                            asm_label: None, init: None,
                            span: Span { lo: start, hi: start },
                        });
                        if p.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                            p.take()?;
                            continue;
                        }
                        let end = p.expect(";")?.span.hi;
                        for member in &mut members[first..] {
                            member.span.hi = end;
                        }
                        if members.len() == first + 1 {
                            let ty = std::mem::replace(&mut members[first].ty, Type::Void);
                            members[first].ty = Self::unwrap_declaration_group(ty);
                        }
                        break;
                    }
                        Ok(())
                    };
                    if marked {self.in_extension(parse_member)?;} else {parse_member(self)?;}
                }
                let close = self.expect("}")?.span;
                if members.is_empty() {
                    return Err(Diagnostic::new(token.span, "empty structs are unsupported"));
                }
                let aggregate = if is_union { Type::Union { tag, members, close } }
                    else { Type::Struct { tag, members, close } };
                while self.peek()?.is_some_and(|t|
                    matches!(t.text.as_ref(), "__attribute__" | "__attribute")) {
                    self.parse_gnu_attributes(None, None, Some(&mut alignments), None, false, None)?;
                }
                if alignments.is_empty() { aggregate }
                else { Type::AggregateAligned(Box::new(aggregate), alignments) }
            }
            "void" => { self.take()?; Type::Void }
            "_Bool" => { self.take()?; Type::Bool }
            "float" => { self.take()?; Type::Floating(FloatRank::Float) }
            "__builtin_va_list" => { self.take()?; Type::BuiltinVaList }
            "_Float128" => { self.require_gnu(token.span,"_Float128")?; self.take()?; Type::Floating(FloatRank::Float128) }
            "double" => {
                self.take()?;
                if self.peek()?.is_some_and(|t| t.text.as_ref() == "long") {
                    self.take()?;
                    Type::Floating(FloatRank::LongDouble)
                } else { Type::Floating(FloatRank::Double) }
            }
            "char" | "short" | "int" | "long" | "unsigned" | "signed" => {
                // C integer declaration specifiers are order-independent:
                // glibc's standard typedef 'long unsigned int size_t' must
                // mean exactly the same type as 'unsigned long int'.
                // Fail closed on duplicates and unsupported long long rather
                // than quietly treating a second specifier as a declarator.
                let mut is_char = false;
                let mut is_short = false;
                let mut is_int = false;
                let mut is_long_double = false;
                let mut long_count = 0u8;
                let mut sign: Option<bool> = None;
                while let Some(next) = self.peek()? {
                    match next.text.as_ref() {
                        "char" if !is_char && !is_int && !is_short && long_count == 0 => is_char = true,
                        "short" if !is_short && !is_char && long_count == 0 => is_short = true,
                        "int" if !is_int && !is_char => is_int = true,
                        "long" if long_count < 2 && !is_char && !is_short => long_count += 1,
                        // C17 permits either 'long double' or 'double long'.
                        "double" if long_count == 1 && !is_int && sign.is_none() => {
                            is_long_double = true;
                            self.take()?;
                            break;
                        }
                        "unsigned" if sign.is_none() => sign = Some(true),
                        "signed" if sign.is_none() => sign = Some(false),
                        "const" => qualifiers.is_const = true,
                        "volatile" => qualifiers.is_volatile = true,
                        "_Atomic" => qualifiers.is_atomic = true,
                        "restrict" | "__restrict" | "__restrict__" =>
                            qualifiers.is_restrict = true,
                        "char" | "short" | "int" | "long" | "unsigned" | "signed" => {
                            return Err(Diagnostic::coded(next.span,
                                DiagnosticCode::SyntaxInvalidDeclaration,
                                "invalid or unsupported integer type-specifier combination"));
                        }
                        _ => break,
                    }
                    self.take()?;
                }
                let base = if is_long_double { Type::Floating(FloatRank::LongDouble) }
                    else if is_char { Type::Char }
                    else if is_short { Type::Short }
                    else if long_count == 2 { Type::LongLong }
                    else if long_count == 1 { Type::Long }
                    else { Type::Int };
                match sign {
                    Some(true) => Type::Unsigned(Box::new(base)),
                    Some(false) => Type::Signed(Box::new(base)),
                    None => base,
                }
            }
            _ if token.kind == TokenKind::TypedefName => {
                self.take()?;
                Type::Alias(token.text.to_string())
            }
            _ => return Err(Diagnostic::new(token.span, "expected a type specifier")),
        };
        let trailing = self.parse_qualifiers()?;
        qualifiers.is_const |= trailing.is_const;
        qualifiers.is_volatile |= trailing.is_volatile;
        qualifiers.is_restrict |= trailing.is_restrict;
        qualifiers.is_atomic |= trailing.is_atomic;
        let ty = if qualifiers.any() {
            Type::Qualified(Box::new(ty), qualifiers)
        } else { ty };
        Ok(Some((ty, first.span.lo)))
    }

    /// Qualifiers are permitted before/after a specifier and on each '*'.
    /// GNU headers spell restrict as __restrict or __restrict__.
    fn parse_qualifiers(&mut self) -> Result<Qualifiers, Diagnostic> {
        let mut result = Qualifiers::default();
        while let Some(token) = self.peek()? {
            match token.text.as_ref() {
                "const" => result.is_const = true,
                "volatile" => result.is_volatile = true,
                "restrict" | "__restrict" | "__restrict__" => result.is_restrict = true,
                "_Atomic" => {
                    // Parenthesized _Atomic(type-name) is a type specifier,
                    // not the type qualifier. Preserve both forms.
                    self.peek()?;
                    if self.second_lookahead.is_none() {
                        self.second_lookahead = Some(
                            self.scanner.next_parser_token(Some(&self.scopes))?
                        );
                    }
                    if self.second_lookahead.as_ref().and_then(Option::as_ref)
                        .is_some_and(|next| next.text.as_ref() == "(") {
                        break;
                    }
                    if result.is_atomic {
                        return Err(Diagnostic::coded(
                            token.span, DiagnosticCode::SyntaxInvalidDeclaration,
                            "duplicate C11 _Atomic qualifier"));
                    }
                    result.is_atomic = true;
                },
                _ => break,
            }
            self.take()?;
        }
        Ok(result)
    }
}

impl ItemSource for Parser<'_> {
    type Error = Diagnostic;

    fn next_item(&mut self) -> Result<Option<ExternalItem>, Self::Error> {
        let marked=if self.pending_file_group.is_some() {self.pending_file_extension}
            else {self.peek()?.is_some_and(|t|t.text.as_ref()=="__extension__")};
        let result=if marked {self.in_extension(|p|p.next_item_inner())} else {self.next_item_inner()};
        self.pending_file_extension=marked && result.is_ok() && self.pending_file_group.is_some();
        result
    }
}

impl Parser<'_> {
    // File-level function specifiers may occur on either side of storage
    // and the complete return type. GNU prefix attributes share the same
    // declaration metadata as the equivalent trailing spelling.
    fn parse_file_function_specifiers(&mut self, is_inline: &mut bool,
        attributes: &mut SymbolAttributes) -> Result<(), Diagnostic>
    {
        loop {
            match self.peek()?.map(|t| t.text).as_deref() {
                Some("inline" | "__inline" | "__inline__") => {
                    self.take()?;
                    *is_inline = true;
                }
                Some("_Noreturn") => {
                    self.take()?;
                    attributes.noreturn = true;
                }
                Some("__attribute__" | "__attribute") => {
                    self.parse_gnu_attributes(None, None, None, Some(attributes), true, None)?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn validate_noreturn_declarator(attrs: SymbolAttributes, ty: &Type, is_typedef: bool,
        span: Span) -> Result<(), Diagnostic>
    {
        // A typedef-name type must be resolved by the checker before its
        // function/object classification is known.
        if attrs.noreturn && (is_typedef || !matches!(ty,
            Type::Function { .. } | Type::VariadicFunction { .. } |
            Type::UnprototypedFunction { .. } | Type::Alias(_)))
        {
            return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxInvalidDeclaration,
                "noreturn requires a non-typedef function declaration"));
        }
        Ok(())
    }

    /// Check deferred prefix function attributes against the completed
    /// declarator (bingordo/compiler#10623). GCC attaches a prefix attribute
    /// list to the declaration that follows, so a bare advisory function
    /// attribute is valid exactly when that declarator is a function;
    /// anything else keeps the immediate diagnostic the prefix position
    /// used to raise, pointed at the attribute spelling. Unlike `noreturn`,
    /// these advisory entries leave no checked metadata in the AST, so a
    /// typedef-name base stays fail-closed here instead of deferring to the
    /// checker. The recorded entries are intentionally retained across a
    /// file-scope comma group so each declarator in the group is checked.
    fn validate_prefix_function_attributes(&self, ty: &Type, is_typedef: bool)
        -> Result<(), Diagnostic>
    {
        let Some(&first) = self.prefix_function_attributes.first() else {
            return Ok(());
        };
        if !is_typedef && matches!(ty,
            Type::Function { .. } | Type::VariadicFunction { .. } |
            Type::UnprototypedFunction { .. })
        {
            return Ok(());
        }
        Err(Diagnostic::coded(first, DiagnosticCode::SyntaxInvalidDeclaration,
            "GNU function attribute requires a function declarator"))
    }

    fn next_item_inner(&mut self) -> Result<Option<ExternalItem>, Diagnostic> {
        self.pending_file_binding = None;
        // A file-scope comma list has a common base/storage but individual
        // declarators, bindings and optional initializers. Consume one on
        // demand so the parser stays incremental even for long lists.
        if let Some((base, start, storage, is_typedef, is_inline, prefix_attributes, implicit_int)) =
            self.pending_file_group.take()
        {
            let mut symbol_attributes = prefix_attributes;
            let (name, mut ty, _, name_span) =
                self.parse_declarator_with_attributes(false, false, Some(&mut symbol_attributes))?.finish(base.clone());
            let asm_label = self.parse_asm_linkage_label()?;
            if is_inline &&
                !matches!(&ty, Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. })
            {
                return Err(Diagnostic::coded(name_span.unwrap_or(Span { lo: start, hi: start }),
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "inline requires a function declarator"));
            }
            while self.peek()?.is_some_and(|t|
                matches!(t.text.as_ref(), "__attribute__" | "__attribute"))
            {
                let signature = match &ty {
                    Type::Function { params, .. } => Some((params.len(), false)),
                    Type::VariadicFunction { params, .. } => Some((params.len(), true)),
                    _ => None,
                };
                self.parse_gnu_attributes(signature, Some(&mut ty), None, Some(&mut symbol_attributes), false, None)?;
            }
            Self::validate_noreturn_declarator(symbol_attributes, &ty, is_typedef,
                name_span.unwrap_or(Span { lo: start, hi: start }))?;
            self.validate_prefix_function_attributes(&ty, is_typedef)?;
            if asm_label.is_some() &&
                (is_typedef || (!matches!(ty, Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. }) && storage != StorageClass::Extern))
            {
                return Err(Diagnostic::coded(name_span.unwrap_or(Span { lo: start, hi: start }),
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "GNU asm linker label requires a non-typedef function or extern object declaration"));
            }
            // The name enters file scope before parsing its own initializer.
            self.pending_file_binding = Some((name.clone(), self.scopes.lookup(&name)));
            self.scopes.declare(&name,
                if is_typedef { Binding::Typedef } else { Binding::Ordinary });
            let init_op = self.peek()?.filter(|t| t.text.as_ref() == "=").map(|t| t.span);
            let init = if init_op.is_some() {
                self.take()?;
                Some(self.parse_initializer()?)
            } else { None };
            if is_typedef {
                if let Some(span) = init_op {
                    return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxInvalidDeclaration,
                        "typedef cannot have an initializer"));
                }
            }
            let end = if self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
                let comma = self.take()?.expect("peeked comma");
                self.pending_file_group = Some((base, start, storage, is_typedef, is_inline, prefix_attributes, implicit_int));
                comma.span.hi
            } else {
                self.expect(";")?.span.hi
            };
            let decl = Decl { symbol_attributes, storage, is_inline, name, name_span, ty, implicit_int, asm_label, init,
                span: Span { lo: start, hi: end } };
            return Ok(Some(if is_typedef {
                ExternalItem::Typedef(decl)
            } else { ExternalItem::Declaration(decl) }));
        }
        // A fresh declaration starts a new prefix-attribute scope; entries
        // recorded for a finished comma group must not leak into it.
        self.prefix_function_attributes.clear();
        // GNU __extension__ only suppresses pedantic diagnostics for the
        // following declaration; it changes neither type nor ABI. Admit
        // precisely this file-scope prefix, without dropping the declaration
        // or interpreting arbitrary GNU extensions as harmless.
        if self.peek()?.is_some_and(|t| t.text.as_ref() == "__extension__") {
            let marker = self.take()?.expect("peeked __extension__");
            if self.peek()?.is_none() {
                return Err(Diagnostic::coded(marker.span,
                    DiagnosticCode::SyntaxInvalidDeclaration,
                    "GNU __extension__ requires a following declaration"));
            }
        }
        if self.peek()?.is_some_and(|t| t.text.as_ref() == "_Static_assert") {
            return Ok(Some(ExternalItem::StaticAssert(self.parse_static_assert()?)));
        }
        let mut prefix_attributes = SymbolAttributes::default();
        while self.peek()?.is_some_and(|t| matches!(t.text.as_ref(), "__attribute__" | "__attribute")) {
            self.parse_gnu_attributes(None, None, None, Some(&mut prefix_attributes), true, None)?;
        }
        let is_typedef = self.peek()?.is_some_and(|t| t.text.as_ref() == "typedef");
        if is_typedef { self.take()?; }
        let storage_span = self.peek()?.map_or(self.eof_span(), |t| t.span);
        // Inline and storage-class specifiers may appear in either order.
        let mut is_inline = false;
        self.parse_file_function_specifiers(&mut is_inline, &mut prefix_attributes)?;
        let leading_tls = self.peek()?.is_some_and(|t|
            matches!(t.text.as_ref(), "__thread" | "_Thread_local"));
        if leading_tls { let tok=self.take()?.expect("peeked TLS"); if tok.text.as_ref()=="__thread" {self.require_gnu(tok.span,"__thread")?;} }
        let mut storage = match self.peek()?.map(|t| t.text).as_deref() {
            Some("static") => { self.take()?; StorageClass::Static },
            Some("extern") => { self.take()?; StorageClass::Extern },
            Some("register") => { self.take()?; StorageClass::Register },
            _ => StorageClass::Default,
        };
        let trailing_tls = self.peek()?.is_some_and(|t|
            matches!(t.text.as_ref(), "__thread" | "_Thread_local"));
        if trailing_tls { let tok=self.take()?.expect("peeked TLS"); if tok.text.as_ref()=="__thread" {self.require_gnu(tok.span,"__thread")?;} }
        if leading_tls && trailing_tls {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "duplicate thread storage specifier"));
        }
        if leading_tls || trailing_tls {
            storage = match storage {
                StorageClass::Default => StorageClass::ThreadLocal,
                StorageClass::Extern => StorageClass::ExternThreadLocal,
                StorageClass::Static => StorageClass::StaticThreadLocal,
                _ => return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                    "thread storage cannot combine with register")),
            };
        }
        if is_typedef && storage != StorageClass::Default {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "typedef cannot combine with storage class"));
        }
        if storage == StorageClass::Register {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "register storage class is not allowed at file scope"));
        }
        // Keep the inline specifier for translation-unit linkage selection.
        self.parse_file_function_specifiers(&mut is_inline, &mut prefix_attributes)?;
        if is_inline && is_typedef {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "inline cannot be combined with typedef"));
        }
        // GNU legacy dialects accept a file-scope declaration whose type
        // specifier is omitted, defaulting the base type to `int` with a
        // -Wimplicit-int diagnostic (bingordo/compiler#10663). Strict ISO
        // modes keep the required-specifier error.
        let omitted = self.omitted_type_specifier_start()?;
        let implicit_int = omitted.is_some();
        let (base, start) = if let Some(span) = omitted {
            // The declarator itself supplies the start offset; no specifier
            // token was consumed.
            (Type::Int, span.lo)
        } else {
            let Some((base, start)) = self.parse_type()? else {
                // EOF only succeeds when no declaration specifiers were consumed.
                // A deferred prefix function attribute still names no declarator,
                // so it keeps the diagnostic the prefix position used to raise.
                if let Some(&span) = self.prefix_function_attributes.first() {
                    return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxInvalidDeclaration,
                        "GNU function attribute requires a function declarator"));
                }
                if is_typedef || is_inline || storage != StorageClass::Default || prefix_attributes != SymbolAttributes::default() {
                    return Err(Diagnostic::new(self.eof_span(), "expected type specifier"));
                }
                return Ok(None);
            };
            (base, start)
        };
        // Also accept function specifiers after the complete return type.
        self.parse_file_function_specifiers(&mut is_inline, &mut prefix_attributes)?;
        if is_inline && is_typedef {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "inline cannot be combined with typedef"));
        }
        if self.peek()?.is_some_and(|t| t.text.as_ref() == ";") {
            // A deferred prefix function attribute still names no declarator,
            // so it keeps the diagnostic the prefix position used to raise.
            if let Some(&span) = self.prefix_function_attributes.first() {
                return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxInvalidDeclaration,
                    "GNU function attribute requires a function declarator"));
            }
            if prefix_attributes != SymbolAttributes::default() { return Err(Diagnostic::new(storage_span, "symbol attribute requires a declarator")); }
            if storage.is_thread_local() {
                return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                    "thread storage requires an object declarator"));
            }
            if is_inline {
                return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                    "inline requires a function declarator"));
            }
            if !matches!(&base, Type::Struct { .. } | Type::Union { .. } | Type::AggregateAligned(..) | Type::Enum { .. } | Type::TagRef(..)) {
                return Err(Diagnostic::coded(self.peek()?.expect("peeked").span,
                    DiagnosticCode::SyntaxExpectedDeclarator,
                    "declaration requires an identifier"));
            }
            if is_typedef {
                return Err(Diagnostic::coded(self.peek()?.expect("peeked").span,
                    DiagnosticCode::SyntaxExpectedDeclarator,
                    "typedef requires a declarator"));
            }
            let semicolon = self.take()?.expect("peeked semicolon");
            return Ok(Some(ExternalItem::Tag(
                base,
                Span { lo: start, hi: semicolon.span.hi },
            )));
        }
        let base = self.wrap_declaration_base(base);
        let mut symbol_attributes = prefix_attributes;
        let (name, mut ty, definition_params, name_span) = self.parse_declarator_with_attributes(false, true, Some(&mut symbol_attributes))?.finish(base.clone());
        let asm_label = self.parse_asm_linkage_label()?;
        if is_inline && !matches!(&ty, Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. }) {
            return Err(Diagnostic::coded(name_span.unwrap_or(storage_span),
                DiagnosticCode::SyntaxInvalidDeclaration,
                "inline requires a function declarator"));
        }
        // GNU permits advisory function attributes following the asm label.
        while self.peek()?.is_some_and(|t|
            matches!(t.text.as_ref(), "__attribute__" | "__attribute"))
        {
            let signature = match &ty {
                Type::Function { params, .. } => Some((params.len(), false)),
                Type::VariadicFunction { params, .. } => Some((params.len(), true)),
                _ => None,
            };
            self.parse_gnu_attributes(signature, Some(&mut ty), None, Some(&mut symbol_attributes), false, None)?;
        }
        Self::validate_noreturn_declarator(symbol_attributes, &ty, is_typedef,
            name_span.unwrap_or(storage_span))?;
        self.validate_prefix_function_attributes(&ty, is_typedef)?;
        if asm_label.is_some() &&
            (is_typedef || (!matches!(ty, Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. }) && storage != StorageClass::Extern))
        {
            return Err(Diagnostic::coded(name_span.unwrap_or(Span { lo: start, hi: start }),
                DiagnosticCode::SyntaxInvalidDeclaration,
                "GNU asm linker label requires a non-typedef function or extern object declaration"));
        }
        let old_style = matches!(&ty, Type::UnprototypedFunction { .. });
        let identifier_list = old_style && definition_params.as_ref().is_some_and(|p| !p.is_empty());
        let function_definition = identifier_list
            || self.peek()?.is_some_and(|token| token.text.as_ref() == "{");
        // GCC places asm labels only on declarations; never silently discard
        // a requested ELF symbol when the declarator starts a body instead.
        if asm_label.is_some() && function_definition {
            return Err(Diagnostic::coded(name_span.unwrap_or(Span { lo: start, hi: start }),
                DiagnosticCode::SyntaxInvalidDeclaration,
                "GNU asm linker label is not allowed on a function definition"));
        }
        self.pending_file_binding = Some((name.clone(), self.scopes.lookup(&name)));
        self.scopes.declare(&name, if is_typedef { Binding::Typedef } else { Binding::Ordinary });

        if storage.is_thread_local() && matches!(&ty, Type::Function { .. } | Type::VariadicFunction { .. } | Type::UnprototypedFunction { .. }) {
            return Err(Diagnostic::coded(storage_span, DiagnosticCode::SyntaxInvalidDeclaration,
                "thread storage requires an object declarator"));
        }
        if function_definition {
            let (result, variadic) = match Self::unwrap_declaration_group(ty) {
                Type::Function { result, .. } => (result, false),
                Type::VariadicFunction { result, .. } => (result, true),
                Type::UnprototypedFunction { result } => (result, false),
                _ => return Err(Diagnostic::coded(self.peek()?.map_or(self.eof_span(), |t| t.span),
                    DiagnosticCode::SyntaxInvalidDeclaration, "function body requires a function declarator")),
            };
            if is_typedef {
                return Err(Diagnostic::new(Span { lo: start, hi: start }, "typedef cannot define a function body"));
            }
            let mut params = definition_params.unwrap_or_default();
            if params.iter().any(|p| p.name.is_empty()) {
                return Err(Diagnostic::new(Span { lo: start, hi: start }, "function definition requires parameter names"));
            }
            self.scopes.enter();
            for param in &params { self.scopes.declare(&param.name, Binding::Ordinary); }
            let parsed = (|| {
                if identifier_list {
                    let mut declared = std::collections::HashMap::new();
                    while !self.peek()?.is_some_and(|t| t.text.as_ref() == "{") {
                        for decl in self.parse_decl_group(false)? {
                            if !params.iter().any(|p| p.name == decl.name) {
                                return Err(Diagnostic::new(decl.span, "declaration does not name an old-style parameter"));
                            }
                            if decl.init.is_some() || !matches!(decl.storage, StorageClass::Default | StorageClass::Register) {
                                return Err(Diagnostic::new(decl.span, "invalid old-style parameter declaration"));
                            }
                            let span = decl.span;
                            if declared.insert(decl.name.clone(), decl).is_some() {
                                return Err(Diagnostic::new(span, "duplicate old-style parameter declaration"));
                            }
                        }
                    }
                    for param in &mut params {
                        let mut decl = declared.remove(&param.name).ok_or_else(||
                            Diagnostic::new(param.span, "old-style parameter requires a declaration"))?;
                        decl.name_span = param.name_span;
                        *param = decl;
                    }
                }
                self.parse_block()
            })();
            self.scopes.leave();
            let (body, end) = parsed?;
            return Ok(Some(ExternalItem::Function(Function {
                symbol_attributes,
                storage,
                is_inline,
                name,
                name_span,
                result: *result,
                implicit_int,
                old_style,
                variadic,
                params,
                body,
                span: Span { lo: start, hi: end },
            })));
        }
        let initializer_operator = self.peek()?.filter(|t| t.text.as_ref() == "=").map(|t| t.span);
        let init = if initializer_operator.is_some() {
            self.take()?;
            Some(self.parse_initializer()?)
        } else {
            None
        };
        if is_typedef {
            if let Some(span) = initializer_operator {
                return Err(Diagnostic::coded(span, DiagnosticCode::SyntaxInvalidDeclaration,
                    "typedef cannot have an initializer"));
            }
        }
        let (end, ty) = if self.peek()?.is_some_and(|t| t.text.as_ref() == ",") {
            let comma = self.take()?.expect("peeked comma");
            self.pending_file_group = Some((base, start, storage, is_typedef, is_inline, prefix_attributes, implicit_int));
            (comma.span.hi, ty)
        } else {
            (self.expect(";")?.span.hi, Self::unwrap_declaration_group(ty))
        };
        let decl = Decl { symbol_attributes, storage, is_inline, name, name_span, ty, implicit_int, asm_label, init, span: Span { lo: start, hi: end } };
        Ok(Some(if is_typedef { ExternalItem::Typedef(decl) } else { ExternalItem::Declaration(decl) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{consume, ItemSink};

    #[derive(Default)]
    struct Collector(Vec<Decl>);
    impl ItemSink for Collector {
        type Error = ();
        fn declaration(&mut self, declaration: Decl) -> Result<(), Self::Error> {
            self.0.push(declaration);
            Ok(())
        }
        fn function(&mut self, _: crate::ast::Function) -> Result<(), Self::Error> {
            unreachable!()
        }
    }

    /// Exercise the parser against an actual one-shot scanner iterator,
    /// not a collected token Vec or a cloned scanner.
    #[test]
    fn parser_owned_token_source_is_lazy_and_matches_borrowed_path() {
        use std::{cell::Cell, rc::Rc, sync::Arc};
        use crate::lexer::{ParserToken, ParserTokenSource, TokenText};

        struct SharedScanner<'a> {
            scanner: Scanner<'a>,
            pulls: Rc<Cell<usize>>,
        }
        impl<'a> ParserTokenSource<'a> for SharedScanner<'a> {
            fn next_parser_token(
                &mut self, _scopes: Option<&Scopes>,
            ) -> Result<Option<ParserToken<'a>>, Diagnostic> {
                self.pulls.set(self.pulls.get() + 1);
                Ok(self.scanner.next_token(None)?.map(|token| ParserToken {
                    kind: token.kind,
                    text: TokenText::Shared(Arc::from(token.text)),
                    span: token.span,
                }))
            }
        }
        let source = "typedef int T; T value; int f(void) { T: goto T; } int g(void) { int T = 3; return T; }";
        let mut ordinary = Parser::new(source);
        let mut expected = Vec::new();
        while let Some(item) = ordinary.next_item().unwrap() {
            expected.push(item);
        }
        let pulls = Rc::new(Cell::new(0));
        let shared = SharedScanner {
            scanner: Scanner::new(source), pulls: Rc::clone(&pulls),
        };
        let mut parsed = Parser::from_parser_token_source(shared, source.len());
        let first = parsed.next_item().unwrap().unwrap();
        assert!(pulls.get() < source.len() / 2,
            "parser should not pull entire source before its first item");
        let mut actual = vec![first];
        while let Some(item) = parsed.next_item().unwrap() {
            actual.push(item);
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn parser_releases_shared_spellings_after_consumption() {
        use std::{collections::VecDeque, sync::Arc};
        use crate::lexer::{ParserToken, ParserTokenSource, TokenText};
        struct Queue(VecDeque<ParserToken<'static>>);
        impl ParserTokenSource<'static> for Queue {
            fn next_parser_token(
                &mut self, _scopes: Option<&Scopes>,
            ) -> Result<Option<ParserToken<'static>>, Diagnostic> {
                Ok(self.0.pop_front())
            }
        }
        let name: Arc<str> = Arc::from("first");
        let second: Arc<str> = Arc::from("second");
        let make = |kind, text: Arc<str>, lo, hi| ParserToken {
            kind, text: TokenText::Shared(text), span: Span { lo, hi },
        };
        let mut source = Queue(VecDeque::from([
            make(TokenKind::Identifier, Arc::from("int"), 0, 3),
            make(TokenKind::Identifier, Arc::clone(&name), 4, 9),
            make(TokenKind::Punctuation, Arc::from(";"), 9, 10),
            make(TokenKind::Identifier, Arc::from("int"), 11, 14),
            make(TokenKind::Identifier, Arc::clone(&second), 15, 21),
            make(TokenKind::Punctuation, Arc::from(";"), 21, 22),
        ]));
        let mut parser = Parser::from_parser_token_source(
            Queue(std::mem::take(&mut source.0)), 22,
        );
        assert!(matches!(parser.next_item().unwrap(),
            Some(ExternalItem::Declaration(ref decl)) if decl.name == "first"));
        assert_eq!(Arc::strong_count(&name), 1,
            "consumed identifier spelling must not remain pinned by the parser");
        assert!(matches!(parser.next_item().unwrap(),
            Some(ExternalItem::Declaration(ref decl)) if decl.name == "second"));
        assert_eq!(Arc::strong_count(&second), 1);
    }

    #[test]
    fn pull_token_source_delivers_items_only_when_requested() {
        use std::{cell::Cell, rc::Rc};
        use crate::lexer::PullTokenSource;

        let source = "int first; int second; int third; int fourth;";
        let mut lexer = Scanner::new(source);
        let calls = Rc::new(Cell::new(0));
        let observed = Rc::clone(&calls);
        let tokens = std::iter::from_fn(move || {
            observed.set(observed.get() + 1);
            lexer.next_token(None).transpose()
        });
        let mut parser = Parser::from_token_source(
            PullTokenSource::new(tokens), source.len(),
        );

        let first = parser.next_item().unwrap().unwrap();
        assert!(matches!(first, ExternalItem::Declaration(ref d) if d.name == "first"));
        assert!(calls.get() < 13, "parser should not pull the whole translation unit");
        let mut names = Vec::new();
        while let Some(item) = parser.next_item().unwrap() {
            let ExternalItem::Declaration(decl) = item else { panic!("declaration expected") };
            names.push(decl.name);
        }
        assert_eq!(names, ["second", "third", "fourth"]);
    }

    #[test]
    fn pull_token_source_matches_scanner_for_typedefs_labels_and_shadowing() {
        use crate::lexer::PullTokenSource;
        let source = "typedef int T; T value; int f(void) { T: goto T; } int g(void) { int T = 3; return T; }";
        let mut regular = Parser::new(source);
        let mut expected = Vec::new();
        while let Some(item) = regular.next_item().unwrap() { expected.push(item); }

        let mut lexer = Scanner::new(source);
        let tokens = std::iter::from_fn(move || lexer.next_token(None).transpose());
        let mut streaming = Parser::from_token_source(
            PullTokenSource::new(tokens), source.len(),
        );
        let mut actual = Vec::new();
        while let Some(item) = streaming.next_item().unwrap() { actual.push(item); }
        assert_eq!(actual, expected, "token-provider parser must match plain scanner");
    }

    #[test]
    fn pull_token_source_keeps_error_recovery_and_eof_locations() {
        use crate::lexer::PullTokenSource;
        let source = "int first; int broken = ; int last;";
        let mut lexer = Scanner::new(source);
        let tokens = std::iter::from_fn(move || lexer.next_token(None).transpose());
        let mut parser = Parser::from_token_source(
            PullTokenSource::new(tokens), source.len(),
        );
        let mut names = Vec::new();
        let errors = parser.for_each_item_recovering(4, |item| {
            if let ExternalItem::Declaration(decl) = item { names.push(decl.name); }
        });
        assert_eq!(names, ["first", "last"]);
        assert_eq!(errors.len(), 1, "one malformed item should not lose the following declaration");
        let incomplete = "int unfinished = ";
        let mut lexer = Scanner::new(incomplete);
        let tokens = std::iter::from_fn(move || lexer.next_token(None).transpose());
        let mut parser = Parser::from_token_source(
            PullTokenSource::new(tokens), incomplete.len(),
        );
        let error = parser.next_item().unwrap_err();
        assert_eq!(error.span, Span { lo: incomplete.len(), hi: incomplete.len() });
    }

    #[test]
    fn c99_goto_and_labels_preserve_forward_references() {
        let item = Parser::new("int f(void) { start: ; goto done; done: return 0; }")
            .next_item().unwrap().unwrap();
        let ExternalItem::Function(function) = item else { panic!("function expected") };
        let Stmt::Block(stmts) = function.body else { panic!("block expected") };
        assert!(matches!(&stmts[0], Stmt::Label { name, .. } if name == "start"));
        assert!(matches!(&stmts[1], Stmt::Goto { target, .. } if target == "done"));
        assert!(matches!(&stmts[2], Stmt::Label { name, .. } if name == "done"));

        let mut parser = Parser::new("typedef int T; int f(void) { T: goto T; }");
        parser.next_item().unwrap().unwrap();
        let item = parser.next_item().unwrap().unwrap();
        let ExternalItem::Function(function) = item else { panic!("function expected") };
        let Stmt::Block(stmts) = function.body else { panic!("block expected") };
        assert!(matches!(&stmts[0], Stmt::Label { name, .. } if name == "T"));
    }

    #[test]
    fn c99_switch_preserves_fallthrough_and_nested_labels() {
        let source = "int f(int x) { switch(x) { case 1: x=2; case 2: { x=3; break; } default: return x; } return 0; }";
        let item = Parser::new(source).next_item().expect("parse").expect("function");
        let ExternalItem::Function(function) = item else { panic!("expected function"); };
        let Stmt::Block(statements) = function.body else { panic!("expected function body"); };
        let Stmt::Switch { control, body } = &statements[0] else { panic!("expected switch"); };
        assert!(matches!(control.without_location(), Expr::Name(name) if name == "x"));
        let Stmt::Block(arms) = body.as_ref() else { panic!("expected switch block"); };
        assert!(matches!(&arms[0], Stmt::Case { .. }));
        assert!(matches!(&arms[1], Stmt::Case { body, .. }
            if matches!(body.as_ref(), Stmt::Block(_))));
        assert!(matches!(&arms[2], Stmt::Default(_)));
    }

    #[test]
    fn c99_switch_parser_rejects_missing_case_colon() {
        let source = "int f(int x) { switch(x) { case 1 return x; } }";
        assert!(Parser::new(source).next_item().is_err());
    }

    #[test]
    fn streams_global_declarations() {
        let mut parser = Parser::new("int a; char *b; long c;");
        let mut sink = Collector::default();
        consume(&mut parser, &mut sink).unwrap();
        assert_eq!(
            sink.0.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(sink.0[0].span, Span { lo: 0, hi: 6 });
        assert_eq!(sink.0[1].ty, Type::Pointer(Box::new(Type::Char)));
    }

    #[test]
    fn streams_function_definitions() {
        let mut parser = Parser::new("void first() { return; } int x; int second() { ; }");
        let first = parser.next_item().unwrap().unwrap();
        match first {
            ExternalItem::Function(f) => {
                assert_eq!(f.name, "first");
                assert_eq!(f.body, Stmt::Block(vec![Stmt::Return(None)]));
            }
            _ => panic!("expected function"),
        }
        assert!(matches!(
            parser.next_item().unwrap(),
            Some(ExternalItem::Declaration(_))
        ));
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Function(f) => assert_eq!(f.name, "second"),
            _ => panic!("expected function"),
        }
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn nested_blocks_and_unterminated_body() {
        let mut parser = Parser::new("void f() { { return; } ; }");
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Function(f) => assert_eq!(
                f.body,
                Stmt::Block(vec![
                    Stmt::Block(vec![Stmt::Return(None)]),
                    Stmt::Expr(None),
                ])
            ),
            _ => panic!("expected function"),
        }
        let mut parser = Parser::new("void f() { { return; }");
        assert!(parser
            .next_item()
            .unwrap_err()
            .message
            .contains("unterminated"));
    }

    #[test]
    fn parses_parameters_locals_and_expressions() {
        let mut parser =
            Parser::new("int add(int a, int b) { int sum = a + b * 2; return sum; } int z;");
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Function(f) => {
                assert_eq!(f.params.len(), 2);
                assert_eq!(f.params[0].name, "a");
                match f.body {
                    Stmt::Block(stmts) => {
                        assert_eq!(stmts.len(), 2);
                        assert!(matches!(
                            &stmts[0],
                            Stmt::Decl(Decl {
                                init: Some(Expr::Binary(BinOp::Add, _, _)),
                                ..
                            })
                        ));
                        assert_eq!(stmts[1], Stmt::Return(Some(Expr::Name("sum".into()))));
                    }
                    _ => panic!("expected block"),
                }
            }
            _ => panic!("expected function"),
        }
        assert!(matches!(
            parser.next_item().unwrap(),
            Some(ExternalItem::Declaration(_))
        ));
    }

    #[test]
    fn parses_control_flow_and_global_initializer() {
        let mut parser = Parser::new("int seed = 7; int f(int n) { while (n) { if (n == 1) break; else n = n - 1; continue; } return n; }");
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => assert_eq!(d.init, Some(Expr::Int(7))),
            _ => panic!("expected declaration"),
        }
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Function(f) => match f.body {
                Stmt::Block(stmts) => {
                    assert!(matches!(&stmts[0], Stmt::While { .. }));
                    assert!(matches!(&stmts[1], Stmt::Return(Some(_))));
                }
                _ => panic!("expected block"),
            },
            _ => panic!("expected function"),
        }
    }

    #[test]
    fn registers_identifiers_before_initializers() {
        let mut parser = Parser::new("int x = x + 1; int f(void) { int y = y + 1; return y; }");
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Declaration(_))));
        assert_eq!(parser.scopes.lookup("x"), Some(Binding::Ordinary));
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Function(_))));
        assert_eq!(parser.scopes.lookup("y"), None);
        assert_eq!(parser.scopes.lookup("f"), Some(Binding::Ordinary));
    }

    #[test]
    fn m10_short_specifiers_parse_in_any_standard_order() {
        for source in [
            "typedef unsigned short int __u_short;",
            "typedef signed short int __int16_t;",
            "typedef short unsigned int U;",
            "typedef int short signed S;",
            "typedef short T;",
            "typedef short int T;",
            "typedef int short T;",
            "short f(unsigned short x) { short y = x; return y; }",
            "int main(void) { return (unsigned short)65537 == 1; }",
        ] {
            let mut parser = Parser::new(source);
            assert!(parser.next_item().is_ok(), "failed to parse: {source}");
        }
        for source in [
            "typedef short long Bad;",
            "typedef long short Bad;",
            "typedef char short Bad;",
            "typedef short short Bad;",
            "typedef unsigned signed short Bad;",
        ] {
            assert!(Parser::new(source).next_item().is_err(),
                "incorrectly accepted {source}");
        }
    }

    #[test]
    fn atomic_types_fail_closed_with_specific_diagnostics() {
        // These spellings are legal C11 but cannot be interpreted as
        // ordinary types or silently desugared into non-atomic accesses.
        // The existing GCC bootstrap remains the supported path.
        for source in [
            "_Atomic int counter;",
            "int _Atomic counter;",
            "typedef _Atomic int Counter;",
            "struct S { _Atomic int state; };",
            "int f(void) { _Atomic int value; return 0; }",
            "int f(_Atomic int *value);",
        ] {
            // These types parse but may never lower as ordinary memory.
            assert!(Parser::new(source).next_item().is_ok(), "{source}");
        }
        let duplicate = Parser::new("_Atomic _Atomic int x;")
            .next_item().expect_err("duplicate qualifier");
        assert!(duplicate.message.contains("duplicate C11 _Atomic qualifier"));
        // Non-atomic input and the ordinary const type qualifier must
        // retain their existing parser behavior.
        assert!(Parser::new("int plain;").next_item().is_ok());
        assert!(Parser::new("const int plain;").next_item().is_ok());
    }

    #[test]
    fn parses_typedefs_and_shadowing() {
        let mut parser = Parser::new("typedef int T; T global; int f(void) { T x; { int T; T = 2; } T y; return 0; }");
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => assert_eq!(d.ty, Type::Alias("T".into())),
            _ => panic!("expected typedef-typed declaration"),
        }
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Function(_))));
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn tracks_ordinary_identifier_scopes() {
        let mut parser = Parser::new("int f(int a) { int b = a; { int a = 3; } return a; } int a;");
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Function(_))));
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Declaration(_))));
        assert_eq!(parser.scopes.lookup("a"), Some(Binding::Ordinary));
        assert_eq!(parser.scopes.lookup("b"), None);
    }

    #[test]
    fn parses_function_prototypes() {
        let mut parser = Parser::new("int f(); long g(int a, char *p); int h(void);");
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => assert_eq!(d.ty, Type::UnprototypedFunction {
                result: Box::new(Type::Int),
            }),
            _ => panic!("expected prototype"),
        }
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => assert_eq!(d.ty, Type::Function {
                result: Box::new(Type::Long),
                params: vec![Type::Int, Type::Pointer(Box::new(Type::Char))],
            }),
            _ => panic!("expected prototype"),
        }
        match parser.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => assert_eq!(d.ty, Type::Function {
                result: Box::new(Type::Int), params: vec![],
            }),
            _ => panic!("expected explicit void prototype"),
        }
        assert!(parser.next_item().unwrap().is_none());
    }


    #[test]
    fn gnu_legacy_mode_defaults_omitted_file_scope_type_specifier_to_int() {
        // bingordo/compiler#10663: LLVM BitBench uuencode.c/uudecode.c omit
        // the function return type; GCC-compatible legacy mode accepts the
        // declaration as returning int and marks it for -Wimplicit-int.
        let mut parser = Parser::new("encode_char(char c) { return 32 + (c & 63); }");
        let ExternalItem::Function(f) = parser.next_item().unwrap().unwrap() else {
            panic!("expected function");
        };
        assert!(f.implicit_int);
        assert_eq!(f.result, Type::Int);
        assert!(!f.old_style);
        assert_eq!(f.params.len(), 1);

        // File-scope declarations and comma groups share the defaulted base,
        // and each declarator is marked like GCC's per-declarator diagnostic.
        let mut parser = Parser::new("handler(int x); foo, bar; static baz;");
        let ExternalItem::Declaration(d) = parser.next_item().unwrap().unwrap() else {
            panic!("expected declaration");
        };
        assert_eq!(d.name, "handler");
        assert!(d.implicit_int);
        assert_eq!(d.ty, Type::Function {
            result: Box::new(Type::Int),
            params: vec![Type::Int],
        });
        for expected in ["foo", "bar", "baz"] {
            let ExternalItem::Declaration(d) = parser.next_item().unwrap().unwrap() else {
                panic!("expected declaration");
            };
            assert_eq!(d.name, expected);
            assert!(d.implicit_int, "{expected}");
            assert_eq!(d.ty, Type::Int, "{expected}");
        }
        assert!(parser.next_item().unwrap().is_none());

        // An identifier-list definition keeps its old-style shape with the
        // defaulted int result (coordinated with mini-c#351).
        let mut parser = Parser::new("foo(a, b) int a; int b; { return a + b; }");
        let ExternalItem::Function(f) = parser.next_item().unwrap().unwrap() else {
            panic!("expected function");
        };
        assert!(f.implicit_int);
        assert!(f.old_style);
        assert_eq!(f.result, Type::Int);
    }

    #[test]
    fn strict_mode_rejects_omitted_file_scope_type_specifier() {
        for source in [
            "encode_char(char c) { return c; }",
            "handler(int x);",
            "foo;",
            "foo, bar;",
            "foo(a, b) int a; int b; { return a + b; }",
        ] {
            let mut parser = Parser::new(source).with_gnu_extensions(GnuExtensions::Disabled);
            let error = parser.next_item().unwrap_err();
            assert_eq!(error.message, "expected a type specifier", "{source}");
        }
    }

    #[test]
    fn omitted_specifier_interception_preserves_type_and_keyword_starts() {
        // A typedef name remains a type specifier, not a declarator name.
        let mut parser = Parser::new("typedef int T; T x;");
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
        let ExternalItem::Declaration(d) = parser.next_item().unwrap().unwrap() else {
            panic!("expected declaration");
        };
        assert!(!d.implicit_int);
        assert_eq!(d.ty, Type::Alias("T".into()));

        // Keyword spellings that are not type specifiers keep their existing
        // errors instead of becoming implicit-int declarator names, and
        // pointer declarators without any specifier still fail closed.
        for source in [
            "static static int x;",
            "__auto_type x = 1;",
            "asm(\"nop\");",
            "*fp;",
        ] {
            assert!(Parser::new(source).next_item().is_err(), "{source}");
        }

        // Explicit specifiers are never marked.
        let mut parser = Parser::new("int f(void) { return 0; } int g;");
        let ExternalItem::Function(f) = parser.next_item().unwrap().unwrap() else {
            panic!("expected function");
        };
        assert!(!f.implicit_int);
        let ExternalItem::Declaration(d) = parser.next_item().unwrap().unwrap() else {
            panic!("expected declaration");
        };
        assert!(!d.implicit_int);
    }

    #[test]
    fn postfix_subscripts_bind_tighter_than_unary_and_arithmetic() {
        let mut parser = Parser::new(
            "int f(int *p, int i) { return *p + p[i + 1] * 2; }"
        );
        let ExternalItem::Function(f) = parser.next_item().unwrap().unwrap() else {
            panic!("expected function");
        };
        let Stmt::Block(body) = f.body else { panic!("expected block") };
        let Stmt::Return(Some(Expr::Binary(BinOp::Add, _, mul))) = &body[0] else {
            panic!("expected addition");
        };
        let Expr::Binary(BinOp::Mul, indexed, _) = mul.as_ref() else {
            panic!("expected multiplication");
        };
        assert!(matches!(indexed.as_ref(), Expr::Index(_, _)));
        let mut parser = Parser::new("int g(int *p) { return (p + 1)[0]; }");
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Function(_))));
        for invalid in ["int f(int *p) { return p[]; }",
                        "int f(int *p) { return p[1; }"] {
            assert!(Parser::new(invalid).next_item().is_err(), "{invalid}");
        }
    }

    #[test]
    fn declarator_binding_order_and_function_pointer_typedefs() {
        let mut p = Parser::new(
            "int *a[3]; int (*b)[3]; typedef int (*Fn)(int); Fn callback; \
             int (*get(int n))(long); int *f(int n) { return 0; }"
        );
        let a = match p.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => d,
            other => panic!("unexpected item: {other:?}"),
        };
        assert_eq!(a.name, "a");
        assert_eq!(a.ty, Type::Array(Box::new(Type::Pointer(Box::new(Type::Int))),
            Some(Box::new(Expr::Int(3)))));
        let b = match p.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => d,
            other => panic!("unexpected item: {other:?}"),
        };
        assert_eq!(b.name, "b");
        assert_eq!(b.ty, Type::Pointer(Box::new(Type::Array(Box::new(Type::Int),
            Some(Box::new(Expr::Int(3)))))));
        let fptr = Type::Pointer(Box::new(Type::Function {
            result: Box::new(Type::Int), params: vec![Type::Int],
        }));
        match p.next_item().unwrap().unwrap() {
            ExternalItem::Typedef(d) => { assert_eq!(d.name, "Fn"); assert_eq!(d.ty, fptr); },
            other => panic!("unexpected item: {other:?}"),
        }
        match p.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => assert_eq!(d.ty, Type::Alias("Fn".into())),
            other => panic!("unexpected item: {other:?}"),
        }
        match p.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => {
                assert_eq!(d.name, "get");
                assert_eq!(d.ty, Type::Function {
                    result: Box::new(Type::Pointer(Box::new(Type::Function {
                        result: Box::new(Type::Int), params: vec![Type::Long],
                    }))),
                    params: vec![Type::Int],
                });
            }
            other => panic!("unexpected item: {other:?}"),
        }
        match p.next_item().unwrap().unwrap() {
            ExternalItem::Function(f) => {
                assert_eq!(f.result, Type::Pointer(Box::new(Type::Int)));
                assert_eq!(f.params[0].name, "n");
            },
            other => panic!("unexpected item: {other:?}"),
        }
        assert!(p.next_item().unwrap().is_none());
    }

    /// Regression for bingordo/compiler#10639: a block-scope declaration
    /// opening with a struct/union/enum specifier rejected comma-separated
    /// declarators with "expected ';', found ','".
    #[test]
    fn tag_declaration_groups_bind_comma_separated_declarators() {
        let mut p = Parser::new(concat!(
            "struct S { int a; };",
            "union U { int a; };",
            "enum E { E0 };",
            "int f(void) {",
            "  struct S a = {1};",
            "  struct S *p = &a, *q = p;",
            "  struct S b, *r = &b;",
            "  union U *u1, *u2;",
            "  enum E e1, *e2;",
            "  return q->a + r->a;",
            "}",
        ));
        for _ in 0..3 { p.next_item().unwrap().unwrap(); }
        let ExternalItem::Function(f) = p.next_item().unwrap().unwrap()
            else { panic!("expected function") };
        let Stmt::Block(stmts) = f.body else { panic!("expected block") };
        assert_eq!(stmts.len(), 10);
        let declared: Vec<&Decl> = stmts[..9].iter().map(|statement| match statement {
            Stmt::Decl(decl) => decl,
            other => panic!("expected declaration, got {other:?}"),
        }).collect();
        assert_eq!(declared.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["a", "p", "q", "b", "r", "u1", "u2", "e1", "e2"]);
        // Each declarator binds its own shape against the shared tag type.
        assert!(!matches!(declared[0].ty, Type::Pointer(_)));
        assert!(declared[0].init.is_some());
        for index in [1usize, 2, 4, 5, 6, 8] {
            assert!(matches!(declared[index].ty, Type::Pointer(_)),
                "declarator {} must be a pointer", declared[index].name);
        }
        assert!(!matches!(declared[3].ty, Type::Pointer(_)));
        assert!(!matches!(declared[7].ty, Type::Pointer(_)));
        // Initializers stay with their own declarator, in source order.
        assert!(declared[1].init.is_some() && declared[2].init.is_some());
        assert!(declared[3].init.is_none() && declared[4].init.is_some());
        assert!(declared[5].init.is_none() && declared[6].init.is_none());
        assert!(matches!(stmts[9], Stmt::Return(Some(_))));
        // A tag-only declaration is still a single Tag statement.
        let mut p = Parser::new("int f(void) { struct S; return 0; }");
        let ExternalItem::Function(f) = p.next_item().unwrap().unwrap()
            else { panic!("expected function") };
        let Stmt::Block(stmts) = f.body else { panic!("expected block") };
        assert!(matches!(stmts[0], Stmt::Tag(_)));
    }

    /// Statement positions keep the single-declarator rule; block items and
    /// for-initializers carry a declaration group.
    #[test]
    fn tag_declaration_groups_stay_single_outside_block_items() {
        let source = "struct S { int a; }; int f(void) { if (1) struct S *x, *y; return 0; }";
        let mut p = Parser::new(source);
        loop {
            match p.next_item() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("accepted {source:?}"),
                Err(error) => {
                    assert!(error.message.contains("multiple declarators"),
                        "unexpected error for {source:?}: {error:?}");
                    break;
                }
            }
        }
        let mut p = Parser::new(
            "struct S { int a; }; int f(void) { for (struct S *x, *y;;) break; return 0; }"
        );
        let mut saw_function = false;
        while let Some(item) = p.next_item().unwrap() {
            let ExternalItem::Function(function) = item else { continue; };
            let Stmt::Block(stmts) = function.body else { panic!("body"); };
            let Stmt::For { init: Some(init), .. } = &stmts[0] else { panic!("for"); };
            let Stmt::DeclGroup(decls) = init.as_ref() else { panic!("declaration group"); };
            assert_eq!(decls.iter().map(|decl| decl.name.as_str()).collect::<Vec<_>>(), ["x", "y"]);
            saw_function = true;
        }
        assert!(saw_function);
    }

    #[test]
    fn comma_declarations_share_inline_aggregate_group_identity() {
        fn group_id(ty: &Type) -> Option<u64> {
            match ty {
                Type::DeclarationGroup { group, .. } => Some(*group),
                Type::Pointer(inner) | Type::Array(inner, _)
                | Type::Qualified(inner, _) | Type::MemberAligned(inner, _) =>
                    group_id(inner),
                Type::Function { result, .. } | Type::VariadicFunction { result, .. }
                | Type::UnprototypedFunction { result } => group_id(result),
                _ => None,
            }
        }

        let mut parser = Parser::new(concat!(
            "struct S { int n; } *p, a[2], b;",
            "struct { int n; } x, y;",
            "struct { int n; } u, v;",
            "struct Single { int n; } one;",
        ));
        let mut declarations = Vec::new();
        while let Some(item) = parser.next_item().unwrap() {
            let ExternalItem::Declaration(decl) = item else { panic!("declaration expected") };
            declarations.push(decl);
        }
        assert_eq!(declarations.len(), 8);
        let named = declarations[..3].iter().map(|decl| group_id(&decl.ty))
            .collect::<Vec<_>>();
        assert!(named[0].is_some() && named.iter().all(|id| *id == named[0]));
        assert!(matches!(declarations[0].ty, Type::Pointer(_)));
        assert!(matches!(declarations[1].ty, Type::Array(_, _)));
        assert!(matches!(&declarations[2].ty, Type::DeclarationGroup { ty, .. }
            if matches!(ty.as_ref(), Type::Struct { tag: Some(tag), .. } if tag == "S")));
        let anonymous = declarations[3..5].iter().map(|decl| group_id(&decl.ty))
            .collect::<Vec<_>>();
        assert!(anonymous[0].is_some() && anonymous.iter().all(|id| *id == anonymous[0]));
        assert_ne!(anonymous[0], named[0]);
        let separate_anonymous = declarations[5..7].iter()
            .map(|decl| group_id(&decl.ty)).collect::<Vec<_>>();
        assert!(separate_anonymous[0].is_some()
            && separate_anonymous.iter().all(|id| *id == separate_anonymous[0]));
        assert_ne!(separate_anonymous[0], anonymous[0]);
        assert!(matches!(declarations[7].ty, Type::Struct { .. }),
            "single declarator keeps the direct base shape");

        let mut parser = Parser::new("typedef struct { int n; } T, *TP;");
        let mut typedefs = Vec::new();
        while let Some(item) = parser.next_item().unwrap() {
            let ExternalItem::Typedef(decl) = item else { panic!("typedef expected") };
            typedefs.push(decl);
        }
        assert_eq!(typedefs.len(), 2);
        let ids = typedefs.iter().map(|decl| group_id(&decl.ty)).collect::<Vec<_>>();
        assert!(ids[0].is_some() && ids[0] == ids[1]);
        assert!(matches!(typedefs[0].ty, Type::DeclarationGroup { .. }));
        assert!(matches!(typedefs[1].ty, Type::Pointer(_)));

        let mut parser = Parser::new(concat!(
            "int f(void) {",
            "  struct L { int n; } a = {0}, *p = &a;",
            "  struct { int n; } x, y;",
            "  return 0;",
            "}",
        ));
        let ExternalItem::Function(function) = parser.next_item().unwrap().unwrap()
            else { panic!("function expected") };
        let Stmt::Block(stmts) = function.body else { panic!("block expected") };
        let locals = stmts.iter().filter_map(|stmt| match stmt {
            Stmt::Decl(decl) => Some(decl), _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(locals.len(), 4);
        assert_eq!(group_id(&locals[0].ty), group_id(&locals[1].ty));
        assert!(group_id(&locals[0].ty).is_some());
        assert!(matches!(locals[1].ty, Type::Pointer(_)));
        assert_eq!(group_id(&locals[2].ty), group_id(&locals[3].ty));
        assert_ne!(group_id(&locals[0].ty), group_id(&locals[2].ty));

        let mut parser = Parser::new(concat!(
            "struct Outer {",
            "  struct Inner { int n; } a, b;",
            "  struct { int n; } *p, q[2];",
            "};",
            "struct Only { struct Solo { int n; } member; };",
        ));
        let Some(ExternalItem::Tag(Type::Struct { members, .. }, _)) =
            parser.next_item().unwrap() else { panic!("outer struct expected") };
        assert_eq!(members.len(), 4);
        assert_eq!(group_id(&members[0].ty), group_id(&members[1].ty));
        assert!(group_id(&members[0].ty).is_some());
        assert_ne!(group_id(&members[0].ty), group_id(&members[2].ty));
        assert_eq!(group_id(&members[2].ty), group_id(&members[3].ty));
        assert!(matches!(members[2].ty, Type::Pointer(_)));
        assert!(matches!(members[3].ty, Type::Array(_, _)));
        let Some(ExternalItem::Tag(Type::Struct { members, .. }, _)) =
            parser.next_item().unwrap() else { panic!("only struct expected") };
        assert!(matches!(&members[0].ty, Type::Struct { tag: Some(tag), .. }
            if tag == "Solo"), "single member keeps the direct base shape");
    }

    #[test]
    fn abstract_parameter_declarators_and_malformed_grouping() {
        let mut p = Parser::new("int h(int (*)(long), int [], char **);");
        let decl = match p.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => d,
            other => panic!("unexpected item: {other:?}"),
        };
        assert_eq!(decl.ty, Type::Function {
            result: Box::new(Type::Int),
            params: vec![
                Type::Pointer(Box::new(Type::Function {
                    result: Box::new(Type::Int), params: vec![Type::Long],
                })),
                Type::Array(Box::new(Type::Int), None),
                Type::Pointer(Box::new(Type::Pointer(Box::new(Type::Char)))),
            ],
        });
        for source in ["int (*bad)(int;", "int a[1;", "int *;", "int f(int,);"] {
            assert!(Parser::new(source).next_item().is_err(), "accepted {source:?}");
        }
    }

    #[test]
    fn c99_abstract_function_parameter_declarators() {
        let mut p = Parser::new("typedef long T; int h(int (int), int (T), int (void), int (int,...));");
        p.next_item().unwrap().unwrap();
        let Some(ExternalItem::Declaration(decl)) = p.next_item().unwrap()
            else { panic!("expected prototype") };
        assert_eq!(decl.ty, Type::Function {
            result: Box::new(Type::Int),
            params: vec![
                Type::Function { result: Box::new(Type::Int), params: vec![Type::Int] },
                Type::Function { result: Box::new(Type::Int), params: vec![Type::Alias("T".into())] },
                Type::Function { result: Box::new(Type::Int), params: vec![] },
                Type::VariadicFunction { result: Box::new(Type::Int), params: vec![Type::Int] },
            ],
        });
        assert!(Parser::new("int h(int (int,));").next_item().is_err());
    }

    #[test]
    fn rejects_malformed_prototypes() {
        let mut parser = Parser::new("int f(int a,);");
        assert!(parser.next_item().is_err());
    }
    #[test]
    fn narrow_string_literal_parses_as_bytes() {
        let mut parser = Parser::new(r#"int main(void) { "hi\n"; return 0; }"#);
        let item = parser.next_item().unwrap().unwrap();
        let ExternalItem::Function(function) = item else { panic!("expected function"); };
        let Stmt::Block(stmts) = function.body else { panic!("expected block"); };
        assert_eq!(stmts[0], Stmt::Expr(Some(Expr::StringLiteral(b"hi\n\0".to_vec()))));
    }
    #[test]
    fn escape_prefix_rules_decode_in_parser_with_token_error_spans() {
        let source = concat!(
            r#"int f(void){ "\n\x000000000000000041\101\0\08";"#,
            r#" '\377'; '\x000041'; '\0'; return 0; }"#,
        );
        let mut parser = Parser::new(source);
        let item = parser.next_item().unwrap().unwrap();
        let ExternalItem::Function(function) = item else { panic!("expected function"); };
        let Stmt::Block(stmts) = function.body else { panic!("expected block"); };
        assert_eq!(stmts[0], Stmt::Expr(Some(Expr::StringLiteral(
            vec![10, 65, 65, 0, 0, b'8', 0]))));
        assert_eq!(stmts[1], Stmt::Expr(Some(Expr::Int(255))));
        assert_eq!(stmts[2], Stmt::Expr(Some(Expr::Int(65))));
        assert_eq!(stmts[3], Stmt::Expr(Some(Expr::Int(0))));

        let source = r#"int f(void){ return "\x"; }"#;
        let start = source.find(r#""\x""#).unwrap();
        let error = Parser::new(source).next_item().unwrap_err();
        assert_eq!(error.message, "hex escape needs a digit");
        assert_eq!(error.span, Span { lo: start, hi: start + r#""\x""#.len() });

        let source = r#"int f(void){ return '\400'; }"#;
        let start = source.find(r"'\400'").unwrap();
        let error = Parser::new(source).next_item().unwrap_err();
        assert_eq!(error.message, "octal character escape exceeds supported byte value");
        assert_eq!(error.span, Span { lo: start, hi: start + r"'\400'".len() });
    }
    #[test]
    fn c99_bitfield_member_declarators_preserve_integer_width_expressions() {
        let mut p = Parser::new(concat!(
            "struct Flags {unsigned int a:3, b:5; signed int c:7; int tail;};",
            "union Choice {unsigned int x:4;long y;};",
            "struct Pending {unsigned int:0;unsigned int x:2;};"
        ));
        let Some(ExternalItem::Tag(Type::Struct { members, .. }, _)) =
            p.next_item().unwrap() else { panic!("struct definition expected") };
        assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["a","b","c","tail"]);
        for (member, width) in members[..3].iter().zip([3,5,7]) {
            let Type::BitField(_, size) = &member.ty else {
                panic!("bit-field syntax must retain its width expression");
            };
            assert!(matches!(size.as_ref(), Expr::Int(v) if *v == width));
        }
        assert!(matches!(&members[3].ty, Type::Int));
        let Some(ExternalItem::Tag(Type::Union { members, .. }, _)) =
            p.next_item().unwrap() else { panic!("union expected") };
        assert!(matches!(&members[0].ty, Type::BitField(_, width)
            if matches!(width.as_ref(), Expr::Int(4))));
        let Some(ExternalItem::Tag(Type::Struct { members, .. }, _)) =
            p.next_item().unwrap() else { panic!("unnamed field parsed") };
        assert_eq!(members[0].name, "");
        assert!(matches!(&members[0].ty, Type::BitField(_, width)
            if matches!(width.as_ref(), Expr::Int(0))));
    }

    #[test]
    fn inline_structs_and_members_parse() {
        let mut p = Parser::new("struct Pair { char a; int b; long c; } item; int f(void) { struct { int x; char y; } obj; obj.x=7; return obj.x; }");
        let item = match p.next_item().unwrap().unwrap() {
            ExternalItem::Declaration(d) => d,
            other => panic!("expected structure: {other:?}"),
        };
        let Type::Struct { tag, members, .. } = item.ty else { panic!("struct expected") };
        assert_eq!(tag.as_deref(), Some("Pair"));
        assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["a","b","c"]);
        let fun = match p.next_item().unwrap().unwrap() {
            ExternalItem::Function(f) => f,
            other => panic!("expected function: {other:?}"),
        };
        let Stmt::Block(body) = fun.body else { panic!("block expected") };
        assert_eq!(body[1], Stmt::Expr(Some(Expr::Assign(
            Box::new(Expr::Member(Box::new(Expr::Name("obj".into())), "x".into(), false)),
            Box::new(Expr::Int(7))
        ))));
        let mut p = Parser::new("int read(struct { long a; } *p) { return p->a; }");
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Function(_)))));
        assert!(matches!(Parser::new("struct Unknown value;").next_item(),
            Ok(Some(ExternalItem::Declaration(Decl { ty: Type::TagRef(TagKind::Struct, _), .. })))));
    }

    #[test]
    fn aggregates_retain_closing_brace_span_across_pack_directives() {
        let source = concat!(
            "struct S { char x;\n",
            "#pragma pack(push, 1)\n",
            " int a, b;\n",
            "#pragma pack(pop)\n",
            "};\n",
            "union U { int x;\n",
            "#pragma pack(push, 2)\n",
            " char c;\n",
            "};\n",
        );
        let mut parser = Parser::new(source);
        let Some(ExternalItem::Tag(Type::Struct { members, close, .. }, _)) =
            parser.next_item().unwrap() else { panic!("struct definition expected") };
        assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["x", "a", "b"]);
        let struct_close = source.find("};").unwrap();
        assert_eq!(close, Span { lo: struct_close, hi: struct_close + 1 });
        assert!(members.iter().all(|member|
            member.span.hi < close.lo
                && member.span.hi >= member.span.lo
                && member.span.lo > source.find('{').unwrap()));
        let Some(ExternalItem::Tag(Type::Union { members, close, .. }, _)) =
            parser.next_item().unwrap() else { panic!("union definition expected") };
        assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["x", "c"]);
        let union_close = source.rfind("};").unwrap();
        assert_eq!(close, Span { lo: union_close, hi: union_close + 1 });
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn false_positive_policy_words_and_pragmas_preserve_parser_spans_in_strict_mode() {
        let source = concat!(
            "int package_diagnostics;\n",
            "/* #pragma pack(1) */\n",
            "struct S { char c;\n",
            "#pragma pack(push, 1)\n",
            " int x;\n",
            "#pragma pack(pop)\n",
            "};\n",
            "int diagnostic_pack_value;\n",
        );
        let mut parser = Parser::new(source).with_gnu_extensions(GnuExtensions::Disabled);
        let Some(ExternalItem::Declaration(first)) = parser.next_item().unwrap() else {
            panic!("first declaration expected");
        };
        assert_eq!(first.name, "package_diagnostics");
        let Some(ExternalItem::Tag(Type::Struct { members, close, .. }, _)) =
            parser.next_item().unwrap() else { panic!("struct definition expected") };
        assert_eq!(members.iter().map(|member| member.name.as_str()).collect::<Vec<_>>(),
            ["c", "x"]);
        let struct_close = source.find("};").unwrap();
        assert_eq!(close, Span { lo: struct_close, hi: struct_close + 1 });
        let Some(ExternalItem::Declaration(last)) = parser.next_item().unwrap() else {
            panic!("last declaration expected");
        };
        assert_eq!(last.name, "diagnostic_pack_value");
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn tag_only_declarations_carry_source_declaration_spans() {
        let source = concat!(
            "int line_one;\n",
            "struct S { int x; };\n",
            "union U { int y; };\n",
            "enum E { A };\n",
            "struct Forward;\n",
            "union ForwardU;\n",
            "enum ForwardE;\n",
            "struct { int anon; };\n",
        );
        let mut parser = Parser::new_with_spans(source);
        let ExternalItem::Declaration(_) = parser.next_item().unwrap().unwrap() else {
            panic!("leading declaration expected");
        };
        for declaration in [
            "struct S { int x; };",
            "union U { int y; };",
            "enum E { A };",
            "struct Forward;",
            "union ForwardU;",
            "enum ForwardE;",
            "struct { int anon; };",
        ] {
            let ExternalItem::Tag(_, span) = parser.next_item().unwrap().unwrap() else {
                panic!("tag declaration expected for {declaration}");
            };
            let lo = source.find(declaration).unwrap();
            assert_eq!(
                span,
                Span { lo, hi: lo + declaration.len() },
                "{declaration}",
            );
        }
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn nested_aggregate_initializers_parse() {
        let mut parser = Parser::new("int a[3] = {1, 2, 3,}; int f(void) { int b[2][2] = {{1,2},{3,4}}; return b[1][0]; }");
        let ExternalItem::Declaration(decl) = parser.next_item().unwrap().unwrap() else { panic!("declaration expected") };
        assert_eq!(decl.init, Some(Expr::Initializer(vec![Expr::Int(1), Expr::Int(2), Expr::Int(3)])));
        let ExternalItem::Function(fun) = parser.next_item().unwrap().unwrap() else { panic!("function expected") };
        let Stmt::Block(stmts) = fun.body else { panic!("block expected") };
        assert!(matches!(&stmts[0], Stmt::Decl(Decl { init: Some(Expr::Initializer(items)), .. }) if items.len() == 2));
        assert!(Parser::new("int a[2]={};").next_item().is_err());
    }

    #[test]
    fn tagged_enums_and_constant_expressions_parse() {
        let mut p = Parser::new("enum Color { RED, GREEN=7, BLUE=GREEN+2, }; enum Color shade=BLUE; int f(void) { enum Color value=RED; return BLUE; }");
        let ExternalItem::Tag(Type::Enum { tag, enumerators }, _) = p.next_item().unwrap().unwrap() else { panic!("enum expected") };
        assert_eq!(tag.as_deref(), Some("Color"));
        assert_eq!(enumerators.len(), 3);
        assert_eq!(enumerators[1].1, Some(Expr::Int(7)));
        let ExternalItem::Declaration(shade) = p.next_item().unwrap().unwrap() else { panic!("enum object expected") };
        assert!(matches!(shade.ty, Type::TagRef(TagKind::Enum, _)));
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Function(_)))));
    }
    #[test]
    fn tag_declarations_and_recursive_pointer_syntax() {
        let mut p = Parser::new("struct Node; struct Node { int value; struct Node *next; }; struct Node *root; int f(void) { struct Node *local; return 0; }");
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Tag(Type::TagRef(TagKind::Struct, _), _)))));
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Tag(Type::Struct { .. }, _)))));
        let ExternalItem::Declaration(root) = p.next_item().unwrap().unwrap() else { panic!("root expected") };
        assert!(matches!(root.ty, Type::Pointer(inner) if matches!(*inner, Type::TagRef(TagKind::Struct, _))));
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Function(_)))));
        let mut p = Parser::new("int f(void) { struct Inner { int a; }; struct Inner *p; return 0; }");
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Function(_)))));
    }
    #[test]
    fn union_declaration_and_member_parse() {
        let mut p = Parser::new("union Word { int i; long l; } word; int f(void) { union { int i; long l; } u; u.i=3; return u.i; }");
        let ExternalItem::Declaration(word) = p.next_item().unwrap().unwrap() else { panic!("union expected") };
        let Type::Union { tag, members, .. } = word.ty else { panic!("union expected") };
        assert_eq!(tag.as_deref(), Some("Word"));
        assert_eq!(members.len(), 2);
        let ExternalItem::Function(fun) = p.next_item().unwrap().unwrap() else { panic!("function expected") };
        let Stmt::Block(body) = fun.body else { panic!("block expected") };
        assert!(matches!(&body[1], Stmt::Expr(Some(Expr::Assign(lhs, _)))
            if matches!(lhs.as_ref(), Expr::Member(_, field, false) if field == "i")));
    }

    #[test]
    fn m10_gnu_extension_prefix_preserves_declaration_checks() {
        let mut p = Parser::new(concat!(
            "__extension__\n",
            "extern long long int llrint (double x) ",
            "__attribute__((__nothrow__,__leaf__));",
            "__extension__ typedef unsigned long long wide_t;",
            "int main(void){return 0;}"
        ));
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Declaration(_)))));
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Typedef(_)))));
        assert!(matches!(p.next_item(), Ok(Some(ExternalItem::Function(_)))));
        assert!(p.next_item().unwrap().is_none());

        for invalid in [
            "__extension__",
            "__extension__ ;",
            "__extension__ int x = ;",
        ] {
            assert!(Parser::new(invalid).next_item().is_err(),
                "must not erase malformed declarations: {invalid}");
        }
        // An omitted type specifier is no longer malformed by itself: the
        // GNU legacy dialect defaults it to int with -Wimplicit-int
        // (bingordo/compiler#10663), with or without the prefix.
        for source in ["__extension__ bogus;", "bogus;"] {
            let ExternalItem::Declaration(d) = Parser::new(source)
                .next_item().unwrap().unwrap() else {
                panic!("expected legacy implicit-int declaration: {source}");
            };
            assert!(d.implicit_int, "{source}");
            assert_eq!(d.ty, Type::Int, "{source}");
        }
        // Strict ISO mode still rejects the omitted specifier, even under
        // the GNU extension prefix: the prefix suppresses pedantic GNU
        // extension diagnostics, not the selected language revision.
        for source in ["__extension__ bogus;", "bogus;"] {
            assert!(Parser::new(source)
                .with_gnu_extensions(GnuExtensions::Disabled)
                .next_item().is_err(), "{source}");
        }
        // Lexical __extension__ now applies to local declarations too.
        assert!(Parser::new(
            "int main(void){__extension__ int x=2;return x;}"
        ).next_item().is_ok());
        assert!(Parser::new(
            "int main(void){__extension__ int x=;return x;}"
        ).next_item().is_err());
    }

    #[test]
    fn m10_float128_glibc_prototype_is_not_long_double() {
        let src = "extern int __fpclassifyf128 (_Float128 __value) __attribute__ ((__nothrow__,__leaf__));";
        let mut parser = Parser::new(src);
        let ExternalItem::Declaration(prototype) = parser.next_item().unwrap().unwrap()
            else { panic!("expected declaration") };
        let Type::Function { result, params } = prototype.ty else {
            panic!("expected function prototype");
        };
        assert_eq!(*result, Type::Int);
        assert_eq!(params, vec![Type::Floating(FloatRank::Float128)]);
        assert!(parser.next_item().unwrap().is_none());
        for invalid in ["typedef unsigned _Float128 T;", "typedef _Float128 long T;",
                        "typedef double _Float128 T;"] {
            assert!(Parser::new(invalid).next_item().is_err(),
                "invalid mixed floating specifiers must fail: {invalid}");
        }
    }

    #[test]
    fn m10_glibc_noreturn_advisory_is_not_an_abi_or_control_flow_assumption() {
        // The exact GNU spelling in the Csmith-preprocessed glibc assert.h.
        // Keep the declaration promise without rewriting function types or
        // changing call lowering in the parser.
        for source in [
            "extern void __assert_fail (const char *__assertion) __attribute__ ((__nothrow__,__leaf__)) __attribute__ ((__noreturn__));",
            "extern void fatal(void) __attribute__((noreturn));",
            "extern int x(int n) __attribute__((__noreturn__,__unused__));",
            "__attribute__((noreturn)) void fatal(void);",
            "extern __attribute__((__noreturn__)) void fatal(void);",
            "_Noreturn extern void fatal(void);",
            "extern _Noreturn void fatal(void);",
            "extern void _Noreturn fatal(void);",
            "void __attribute__((noreturn)) fatal(void);",
        ] {
            let mut parser = Parser::new(source);
            let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap() else {
                panic!("expected function declaration: {source}");
            };
            assert!(decl.symbol_attributes.noreturn, "{source}");
        }
        // No arguments, never on a data object; unsafe call/ABI-changing
        // attributes remain unsupported rather than silently discarded.
        for source in [
            "extern void bad(void) __attribute__((__noreturn__(1)));",
            "int object __attribute__((__noreturn__));",
            "__attribute__((noreturn)) int object;",
            "_Noreturn int object;",
            "_Noreturn int (*ptr)(void);",
            "typedef _Noreturn void T(void);",
            "extern void bad(void) __attribute__((__returns_twice__));",
            "extern void bad(void) __attribute__((__ms_abi__));",
        ] {
            let mut parser = Parser::new(source);
            assert!(parser.next_item().is_err(), "invalid GNU declaration: {source}");
        }
    }

    #[test]
    fn m10_float_declarations_preserve_three_distinct_types() {
        let src = concat!(
            "typedef float float_t; typedef double double_t;",
            "extern int __fpclassify(double __value) __attribute__((__nothrow__,__leaf__));",
            "extern double nexttoward(double x, long double y);",
            "extern long double sqrtl(long double x);",
            "extern float nexttowardf(float x, double long y);",
        );
        let mut parser = Parser::new(src);
        let ExternalItem::Typedef(f) = parser.next_item().unwrap().unwrap()
            else { panic!("float typedef required") };
        assert_eq!(f.ty, Type::Floating(FloatRank::Float));
        let ExternalItem::Typedef(d) = parser.next_item().unwrap().unwrap()
            else { panic!("double typedef required") };
        assert_eq!(d.ty, Type::Floating(FloatRank::Double));
        for _ in 0..4 {
            assert!(matches!(parser.next_item(), Ok(Some(ExternalItem::Declaration(_)))));
        }
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn m10_float_specifier_mixes_fail_closed() {
        for src in [
            "typedef unsigned float Invalid;",
            "typedef signed double Invalid;",
            "typedef long long double Invalid;",
            "typedef short double Invalid;",
            "typedef double int Invalid;",
            "typedef float long Invalid;",
        ] {
            assert!(Parser::new(src).next_item().is_err(),
                "incorrectly accepted {src}");
        }
    }

    #[test]
    fn integer_casts_preserve_type_names_and_precedence() {
        let mut parser = Parser::new("typedef unsigned int U; int f(int c) { return (U)c + (unsigned char)'a'; }");
        assert!(matches!(parser.next_item(), Ok(Some(ExternalItem::Typedef(..)))));
        let ExternalItem::Function(fun) = parser.next_item().unwrap().unwrap() else { panic!("function expected"); };
        let Stmt::Block(body) = fun.body else { panic!("body expected"); };
        let Stmt::Return(Some(Expr::Binary(BinOp::Add, lhs, rhs))) = &body[0] else { panic!("sum expected"); };
        assert!(matches!(lhs.as_ref(), Expr::Cast(Type::Alias(name), inner)
            if name == "U" && matches!(inner.as_ref(), Expr::Name(name) if name == "c")));
        assert!(matches!(rhs.as_ref(), Expr::Cast(Type::Unsigned(inner), _)
            if **inner == Type::Char));
        let mut parser = Parser::new("int f(int x) { return (x) + 1; }");
        assert!(matches!(parser.next_item(), Ok(Some(ExternalItem::Function(_)))));
        assert!(matches!(Parser::new("int f(int x) { return (const int)x; }")
            .next_item(), Ok(Some(ExternalItem::Function(_)))));
        let ExternalItem::Function(fun) = Parser::new(
            "int f(void) { return (void*)0 == (unsigned *)0; }"
        ).next_item().unwrap().unwrap() else { panic!("function expected"); };
        let Stmt::Block(stmts) = fun.body else { panic!("block expected"); };
        let Stmt::Return(Some(Expr::Binary(BinOp::Eq, left, right))) = &stmts[0]
            else { panic!("cast comparison expected"); };
        assert!(matches!(left.as_ref(), Expr::Cast(Type::Pointer(inner), _)
            if matches!(inner.as_ref(), Type::Void)));
        assert!(matches!(right.as_ref(), Expr::Cast(Type::Pointer(inner), _)
            if matches!(inner.as_ref(), Type::Unsigned(_))));
        assert!(Parser::new("int f(int x) { return (unsigned *name)x; }")
            .next_item().is_err());
    }

    #[test]
    fn enum_tag_and_atomic_casts_preserve_type_name_spellings() {
        let mut parser = Parser::new(concat!(
            "enum E { A = 0, B = 1 }; typedef enum E E; ",
            "typedef _Atomic int AI; ",
            "enum E via_tag(int i) { return (enum E)i; } ",
            "enum E via_alias(int i) { return (E)i; } ",
            "int atomic_tag(int i) { return (_Atomic(int))i; } ",
            "int atomic_alias(int i) { return (AI)i; }"
        ));
        fn returned_cast_type(item: ExternalItem) -> Type {
            let ExternalItem::Function(function) = item else {
                panic!("expected function");
            };
            let Stmt::Block(statements) = function.body else {
                panic!("expected function body");
            };
            let Stmt::Return(Some(Expr::Cast(ty, inner))) = &statements[0] else {
                panic!("expected cast return");
            };
            assert!(matches!(inner.as_ref(), Expr::Name(name) if name == "i"));
            ty.clone()
        }
        assert!(matches!(
            parser.next_item().unwrap().unwrap(),
            ExternalItem::Tag(Type::Enum { tag: Some(tag), .. }, _) if tag == "E"
        ));
        for _ in 0..2 {
            assert!(matches!(parser.next_item().unwrap().unwrap(), ExternalItem::Typedef(_)));
        }
        assert_eq!(returned_cast_type(parser.next_item().unwrap().unwrap()),
            Type::TagRef(TagKind::Enum, "E".into()));
        assert_eq!(returned_cast_type(parser.next_item().unwrap().unwrap()),
            Type::Alias("E".into()));
        assert_eq!(returned_cast_type(parser.next_item().unwrap().unwrap()),
            Type::Atomic(Box::new(Type::Int)));
        assert_eq!(returned_cast_type(parser.next_item().unwrap().unwrap()),
            Type::Alias("AI".into()));
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn c99_inline_aggregate_type_names_in_compound_literals_and_sizeof_parse() {
        let source = concat!(
            "int first(void){return ((struct {int a;long b;})",
            "{.a=3,.b=5}).a;}",
            "int second(void){return ((union NewTag {int x;long y;})",
            "{.y=9}).y;}",
            "int third(void){return sizeof(struct {int x;long y;});}",
        );
        let mut parser = Parser::new(source);
        let Some(ExternalItem::Function(first)) = parser.next_item().unwrap() else {
            panic!("first function");
        };
        let Stmt::Block(stmts) = first.body else { panic!("body") };
        let Stmt::Return(Some(Expr::Member(base, name, false))) = &stmts[0] else {
            panic!("member from inline aggregate literal");
        };
        assert_eq!(name, "a");
        assert!(matches!(base.as_ref(), Expr::CompoundLiteral(
            Type::Struct { tag: None, members, .. }, _
        ) if members.len() == 2));
        let Some(ExternalItem::Function(second)) = parser.next_item().unwrap() else {
            panic!("second function");
        };
        let Stmt::Block(stmts) = second.body else { panic!("body") };
        assert!(matches!(&stmts[0], Stmt::Return(Some(Expr::Member(base, name, false)))
            if name == "y" && matches!(base.as_ref(), Expr::CompoundLiteral(
                Type::Union { tag: Some(name), members, .. }, _
            ) if name == "NewTag" && members.len() == 2)));
        let Some(ExternalItem::Function(third)) = parser.next_item().unwrap() else {
            panic!("third function");
        };
        let Stmt::Block(stmts) = third.body else { panic!("body") };
        assert!(matches!(&stmts[0], Stmt::Return(Some(Expr::SizeofType(
            Type::Struct { tag: None, members, .. }
        ))) if members.len() == 2));
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn c99_compound_literals_parse_as_postfix_lvalues_and_sizeof_expressions() {
        let src = concat!(
            "typedef int Word;",
            "struct Pair {int left; int right;};",
            "int f(void) {",
            "  int *p=(int[]){1,2,3};",
            "  int x=(struct Pair){.right=7,.left=2}.right;",
            "  int y=sizeof (int[]){1,2,3};",
            "  return ((Word){5}) + p[1] + x + y;",
            "}",
        );
        let mut parser = Parser::new(src);
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Tag(..))));
        let Some(ExternalItem::Function(function)) = parser.next_item().unwrap() else {
            panic!("expected function");
        };
        let Stmt::Block(statements) = function.body else { panic!("body"); };
        let Stmt::Decl(pointer) = &statements[0] else { panic!("pointer declaration"); };
        assert!(matches!(pointer.init.as_ref(), Some(Expr::CompoundLiteral(
            Type::Array(_, None), initializer
        )) if matches!(initializer.as_ref(), Expr::Initializer(values) if values.len()==3)));
        let Stmt::Decl(member) = &statements[1] else { panic!("member declaration"); };
        assert!(matches!(member.init.as_ref(), Some(Expr::Member(base, field, false))
            if field == "right" &&
            matches!(base.as_ref(), Expr::CompoundLiteral(Type::TagRef(..), _))));
        let Stmt::Decl(size) = &statements[2] else { panic!("sizeof declaration"); };
        assert!(matches!(size.init.as_ref(), Some(Expr::SizeofExpr(inner))
            if matches!(inner.as_ref(), Expr::CompoundLiteral(..))));
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn sizeof_pointer_type_name_preserves_undeclared_tag_reference() {
        let ExternalItem::Function(function) = Parser::new(
            "int f(void) { return sizeof(struct Future *); }"
        ).next_item().unwrap().unwrap() else {
            panic!("expected function");
        };
        let Stmt::Block(statements) = function.body else { panic!("expected block") };
        let Stmt::Return(Some(Expr::SizeofType(ty))) = &statements[0] else {
            panic!("expected sizeof(type-name)");
        };
        assert_eq!(ty,
            &Type::Pointer(Box::new(Type::TagRef(TagKind::Struct, "Future".into()))));
    }

    #[test]
    fn c99_sizeof_grouped_and_compound_literal_operands_include_postfix() {
        fn returned(parser: &mut Parser<'_>) -> Expr {
            let Some(ExternalItem::Function(function)) = parser.next_item().unwrap()
            else { panic!("function expected"); };
            let Stmt::Block(statements) = function.body else { panic!("function body"); };
            let Stmt::Return(Some(expression)) = statements.last().expect("return statement")
            else { panic!("return expression expected"); };
            expression.without_location().clone()
        }
        fn sizeof_operand(expr: &Expr) -> &Expr {
            let Expr::SizeofExpr(operand) = expr.without_location() else {
                panic!("expected sizeof expression, got {expr:?}");
            };
            operand.without_location()
        }
        let mut parser = Parser::new(concat!(
            "typedef int T;",
            "struct S { long a; char c; };",
            "int grouped(void) { int a[4]; return sizeof (a)[0]; }",
            "int member(void) { return sizeof (struct S){0}.c; }",
            "int compound_index(void) { return sizeof (int[2]){3,4}[1]; }",
            "int chained(void) { int a[2][3]; return sizeof (a)[1][2]; }",
            "int ungrouped(void) { int a[4]; return sizeof a[0]; }",
            "int typedef_size(void) { return sizeof (T); }",
        ));
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Typedef(_))));
        assert!(matches!(parser.next_item().unwrap(), Some(ExternalItem::Tag(..))));

        let grouped = returned(&mut parser);
        assert!(matches!(sizeof_operand(&grouped), Expr::Index(base, index)
            if matches!(base.without_location(), Expr::Name(name) if name == "a")
            && matches!(index.without_location(), Expr::Int(0))));
        let member = returned(&mut parser);
        assert!(matches!(sizeof_operand(&member), Expr::Member(base, field, false)
            if field == "c"
            && matches!(base.without_location(), Expr::CompoundLiteral(..))));
        let compound_index = returned(&mut parser);
        assert!(matches!(sizeof_operand(&compound_index), Expr::Index(base, index)
            if matches!(base.without_location(), Expr::CompoundLiteral(..))
            && matches!(index.without_location(), Expr::Int(1))));
        let chained = returned(&mut parser);
        assert!(matches!(sizeof_operand(&chained), Expr::Index(inner, outer)
            if matches!(inner.without_location(), Expr::Index(base, first)
                if matches!(base.without_location(), Expr::Name(name) if name == "a")
                && matches!(first.without_location(), Expr::Int(1)))
            && matches!(outer.without_location(), Expr::Int(2))));
        let ungrouped = returned(&mut parser);
        assert!(matches!(sizeof_operand(&ungrouped), Expr::Index(base, index)
            if matches!(base.without_location(), Expr::Name(name) if name == "a")
            && matches!(index.without_location(), Expr::Int(0))));
        let typedef_size = returned(&mut parser);
        assert!(matches!(typedef_size.without_location(), Expr::SizeofType(_)));
        assert!(parser.next_item().unwrap().is_none());

        fn parse_fails(source: &str) -> bool {
            let mut parser = Parser::new(source);
            loop {
                match parser.next_item() {
                    Ok(Some(_)) => {}
                    Ok(None) => return false,
                    Err(_) => return true,
                }
            }
        }
        for source in [
            "int f(void){int a[4]; return sizeof (a)[0;}",
            "int f(void){return sizeof (struct {int x;}){0}.;}",
            "int f(void){return sizeof (int)[0];}",
            "typedef int T; int f(void){return sizeof (T)[0];}",
        ] {
            assert!(parse_fails(source), "invalid sizeof operand accepted: {source}");
        }
    }

    #[test]
    fn m10_decimal_float_literals_keep_type_rank_and_full_lexeme() {
        for (literal, rank) in [
            ("0.5f", FloatRank::Float),
            ("1e+3", FloatRank::Double),
            ("1.25L", FloatRank::LongDouble),
            (".125F", FloatRank::Float),
            ("0x1.0p-100f", FloatRank::Float),
        ] {
            let src = format!("double value(void) {{ return {literal}; }}");
            let mut parser = Parser::new(&src);
            let item = parser.next_item().unwrap().unwrap();
            let ExternalItem::Function(fun) = item else { panic!("function"); };
            let Stmt::Block(stmts) = fun.body else { panic!("body"); };
            let Stmt::Return(Some(Expr::FloatLiteral(text, actual))) = &stmts[0] else {
                panic!("float literal expected");
            };
            assert_eq!(text, literal);
            assert_eq!(*actual, rank);
        }
        for malformed in ["1e+", "0.5ff", "0x1p+"] {
            let src = format!("double value(void) {{ return {malformed}; }}");
            assert!(Parser::new(&src).next_item().is_err(), "{malformed}");
        }
    }


    #[test]
    fn m10_block_declaration_lists_share_one_scope_and_keep_shapes() {
        let source = "int use(void) { typedef int Word, Other; \
            Word i=3, j=i+4; int *p=&i, k=2; return *p+j+k; }";
        let mut parser = Parser::new(source);
        let Some(ExternalItem::Function(fun)) = parser.next_item().unwrap() else {
            panic!("function required");
        };
        let Stmt::Block(stmts) = fun.body else { panic!("block required") };
        assert_eq!(stmts.len(), 7);
        let names = stmts.iter().filter_map(|stmt| match stmt {
            Stmt::Decl(d) => Some(d.name.as_str()),
            _ => None,
        }).collect::<Vec<_>>();
        assert_eq!(names, ["i", "j", "p", "k"]);
        assert!(matches!(stmts[0], Stmt::Typedef(_)));
        assert!(matches!(stmts[1], Stmt::Typedef(_)));
        assert!(matches!(stmts[6], Stmt::Return(_)));
        assert!(parser.next_item().unwrap().is_none());
    }

    #[test]
    fn m10_block_list_rejects_malformed_declarators_and_initializers() {
        for source in [
            "int f(void){ int a,; return 0; }",
            "int f(void){ int a=1,b=; return a; }",
            "int f(void){ typedef int A,B=1; return 0; }",
            "int f(void){ int a=1,,b=2; return a; }",
            "int f(void){ for(int i=0,;i<2;i++) return 0; return 0; }",
        ] {
            assert!(Parser::new(source).next_item().is_err(), "{source}");
        }
    }


    #[test]
    fn asm2_basic_asm_is_a_function_body_statement_not_linkage_alias() {
        let source = r#"int f(void) { __asm__ volatile ("nop" ";" "mfence"); asm(""); return 1; }"#;
        let Some(ExternalItem::Function(function)) =
            Parser::new(source).next_item().unwrap() else { panic!("function expected"); };
        let Stmt::Block(statements) = function.body else { panic!("body expected"); };
        assert!(matches!(&statements[0],
            Stmt::BasicAsm { template, .. } if template == "nop;mfence"));
        assert!(matches!(&statements[1],
            Stmt::BasicAsm { template, .. } if template.is_empty()));
        assert!(matches!(&statements[2], Stmt::Return(_)));
    }

    #[test]
    fn asm2_basic_asm_rejects_extended_asm_and_nonliteral_templates() {
        for source in [
            r#"int f(void) { asm("nop" : "=r"(x) : : "memory" : label); return 0; }"#,
            r#"int f(void) { asm goto ("jmp %l0" : : : : label); label: return 0; }"#,
            r#"int f(void) { asm(0); return 0; }"#,
            r#"int f(void) { asm("nop" "\0" "ret"); return 0; }"#,
            r#"int f(void) { asm("nop" { return 0; }"#,
        ] {
            assert!(Parser::new(source).next_item().is_err(),
                "accepted unsupported basic asm spelling: {source}");
        }
    }

    #[test]
    fn asm2_extended_clobber_only_syntax_is_separate_from_basic_asm() {
        let src=r#"int f(void) {
            __asm__ volatile ("mfence" : : : "memory");
            asm ("" : : : "cc", "memory");
            asm ("nop" : : :);
            return 1;
        }"#;
        let Some(ExternalItem::Function(f)) =
            Parser::new(src).next_item().unwrap() else {panic!("expected function")};
        let Stmt::Block(stmts)=f.body else {panic!("expected compound body")};
        assert!(matches!(&stmts[0],Stmt::ExtendedAsm{template,clobbers,..}
            if template=="mfence" && clobbers==&["memory"]));
        assert!(matches!(&stmts[1],Stmt::ExtendedAsm{template,clobbers,..}
            if template.is_empty() && clobbers==&["cc","memory"]));
        assert!(matches!(&stmts[2],Stmt::ExtendedAsm{template,clobbers,..}
            if template=="nop" && clobbers.is_empty()));
    }

    #[test]
    fn asm2_extended_rejects_unsupported_operands_and_malformed_clobber_groups() {
        for src in [


            r#"int f(void) { asm("nop" ::: "memory",); }"#,
            r#"int f(void) { asm("nop" :: "memory"); }"#,
            r#"int f(void) { asm("nop" : : : "memory" : label); }"#,
            r#"int f(void) { asm("nop" : : : 3); }"#,
        ] {
            assert!(Parser::new(src).next_item().is_err(),
                "unexpectedly accepted unsupported extended asm: {src}");
        }
    }
    #[test]
    fn asm2_p5_single_gp_input_and_output_are_preserved_separately() {
        let source=r#"int f(int x) {
            int y=0;
            __asm__ volatile("movl %1, %0" : "=r"(y) : "r"(x) : "cc");
            return y;
        }"#;
        let Some(ExternalItem::Function(f))=Parser::new(source).next_item().unwrap()
        else {panic!("function expected")};
        let Stmt::Block(stmts)=f.body else {panic!("block expected")};
        assert!(matches!(&stmts[1],Stmt::ExtendedAsm{template,outputs,inputs,clobbers,..}
            if template=="movl %1, %0"
                && outputs.len()==1 && outputs[0].constraint=="=r"
                && inputs.len()==1 && inputs[0].constraint=="r"
                && clobbers==&["cc"]));
    }
    #[test]
    fn asm2_p5_operand_syntax_rejects_malformed_constraints() {
        for source in [
            r#"int f(void){ asm("nop":"=r"(x),:"r"(z)); }"#,
            r#"int f(void){ asm("nop":"=r"x:"r"(z)); }"#,
            r#"int f(void){ asm("nop":"=r"(x):"r"(z):"memory",); }"#,
        ] {
            assert!(Parser::new(source).next_item().is_err(),"{source}");
        }
    }
    #[test]
    fn asm_multiple_inputs_preserve_all_operands() {
        let src = r#"int f(int z, int y, int w) {
            int x;
            asm("nop":"=r"(x):"r"(z),"r"(y),"r"(w));
            return x;
        }"#;
        let Some(ExternalItem::Function(f)) = Parser::new(src).next_item().unwrap()
        else { panic!("function expected") };
        let Stmt::Block(stmts) = f.body else { panic!("block expected") };
        assert!(matches!(&stmts[1], Stmt::ExtendedAsm { outputs, inputs, .. }
            if outputs.len() == 1 && inputs.len() == 3
                && inputs.iter().all(|operand| operand.constraint == "r")));
    }

    #[test]
    fn asm3_named_operands_preserve_labels_and_source_template() {
        let source=r#"int f(int x) {
            int y=0;
            __asm__ volatile("movl %[input], %[output]"
                : [output] "=r"(y) : [input] "r"(x) : "cc");
            return y;
        }"#;
        let Some(ExternalItem::Function(f))=Parser::new(source).next_item().unwrap()
        else {panic!("function expected")};
        let Stmt::Block(stmts)=f.body else {panic!("block expected")};
        let Stmt::ExtendedAsm {template,outputs,inputs,..}=&stmts[1]
        else {panic!("asm expected")};
        assert_eq!(template,"movl %[input], %[output]");
        assert_eq!(outputs[0].name.as_deref(),Some("output"));
        assert_eq!(outputs[0].constraint,"=r");
        assert_eq!(inputs[0].name.as_deref(),Some("input"));
        assert_eq!(inputs[0].constraint,"r");
    }

    #[test]
    fn asm3_malformed_operand_label_rejects_before_sema() {
        for src in [
            r#"int f(int x) { int y; asm("nop" : [x "=r"(y) : "r"(x)); }"#,
            r#"int f(int x) { int y; asm("nop" : [] "=r"(y) : "r"(x)); }"#,
            r#"int f(int x) { int y; asm("nop" : [42] "=r"(y) : "r"(x)); }"#,
            r#"int f(int x) { int y; asm("nop" : [output] "=r"(y) : [x] "r"(x), [bad "r"(x)); }"#,
        ] {
            assert!(Parser::new(src).next_item().is_err(),"invalid source: {src}");
        }
    }

    #[test]
    fn gnu_word_mode_preserves_glibc_register_t_abi_width() {
        let source = "typedef int register_t __attribute__ ((__mode__ (__word__)));";
        let Some(ExternalItem::Typedef(decl)) =
            Parser::new(source).next_item().unwrap() else {panic!("typedef expected");};
        assert_eq!(decl.name, "register_t");
        assert_eq!(decl.ty, Type::Long);
        let source = "typedef unsigned int uword_t __attribute__((mode(word)));";
        let Some(ExternalItem::Typedef(decl)) =
            Parser::new(source).next_item().unwrap() else {panic!("typedef expected");};
        assert_eq!(decl.ty, Type::Unsigned(Box::new(Type::Long)));
    }

    #[test]
    fn gnu_word_mode_rejects_unrelated_layout_and_abi_modes() {
        for src in [
            "typedef int short_t __attribute__((__mode__(__QI__)));",
            "typedef int other_t __attribute__((mode(__DI__)));",
            "typedef long long scalar_t __attribute__((mode(word)));",
            "typedef int *ptr_t __attribute__((mode(word)));",
            "int f(void) __attribute__((mode(word)));",
            "typedef int malformed_t __attribute__((mode));",
        ] {
            assert!(Parser::new(src).next_item().is_err(), "{src}");
        }
    }

    #[test]
    fn glibc_static_inline_helpers_keep_internal_linkage() {
        for keyword in ["inline", "__inline", "__inline__"] {
            let src = format!("static {keyword} int helper(int x) {{ return x + 1; }}");
            let Some(ExternalItem::Function(func)) =
                Parser::new(&src).next_item().unwrap() else {panic!("static inline function expected");};
            assert_eq!(func.name, "helper");
            assert_eq!(func.storage, StorageClass::Static);
        }
        for src in [
            "inline static int helper(int x) { return x; }",
            "static int inline helper(int x) { return x; }",
            "static inline inline int helper(int x) { return x; }",
        ] {
            let Some(ExternalItem::Function(func)) = Parser::new(src).next_item().unwrap()
                else { panic!("expected static inline function: {src}") };
            assert_eq!(func.storage, StorageClass::Static);
        }
        for src in [
            "static inline struct S { int x; };",
            "inline static int global;",
            "static inline int global;",
        ] {
            assert!(Parser::new(src).next_item().is_err(), "{src}");
        }
    }

    #[test]
    fn c99_external_inline_specifiers_are_preserved() {
        let mut parser = Parser::new("inline int f(void), g(void); extern inline int f(void){return 1;} int g(void){return 2;}");
        for _ in 0..2 {
            let Some(ExternalItem::Declaration(d)) = parser.next_item().unwrap() else {panic!("declaration")};
            assert!(d.is_inline);
            assert_eq!(d.storage, StorageClass::Default);
        }
        let Some(ExternalItem::Function(f)) = parser.next_item().unwrap() else {panic!("function")};
        assert!(f.is_inline);
        assert_eq!(f.storage, StorageClass::Extern);
        let Some(ExternalItem::Function(g)) = parser.next_item().unwrap() else {panic!("function")};
        assert!(!g.is_inline);
    }

    #[test]
    fn glibc_union_extension_member_retains_64_bit_layout_type() {
        let src = "typedef union { __extension__ unsigned long long int a; unsigned int b; } counter_t;";
        let Some(ExternalItem::Typedef(decl)) = Parser::new(src).next_item().unwrap()
        else { panic!("typedef expected"); };
        let Type::Union { members, .. } = decl.ty else {panic!("union expected")};
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].name, "a");
        assert_eq!(members[0].ty, Type::Unsigned(Box::new(Type::LongLong)));
        assert_eq!(members[1].ty, Type::Unsigned(Box::new(Type::Int)));
        for malformed in [
            "typedef union { __extension__ ; } bad_t;",
            "typedef union { __extension__ } bad_t;",
        ] {
            assert!(Parser::new(malformed).next_item().is_err(), "{malformed}");
        }
    }

    #[test]
    fn glibc_alloc_size_is_checked_without_abi_rewrite() {
        for source in [
            "void *allocate(unsigned long n) __attribute__((alloc_size(1)));",
            "void *allocate(unsigned long m, unsigned long n) __attribute__((__alloc_size__(1, 2)));",
        ] {
            let Some(ExternalItem::Declaration(decl)) =
                Parser::new(source).next_item().unwrap() else {panic!("function declaration expected")};
            assert!(matches!(decl.ty, Type::Function { .. }));
        }
        for source in [
            "int x __attribute__((alloc_size(1)));",
            "void *allocate(unsigned long n) __attribute__((alloc_size(0)));",
            "void *allocate(unsigned long n) __attribute__((alloc_size(2)));",
            "void *allocate(unsigned long n) __attribute__((alloc_size(1, 1)));",
            "void *allocate(unsigned long n) __attribute__((alloc_size(x)));",
            "void *allocate(unsigned long n) __attribute__((alloc_size(1,)));",
        ] {
            assert!(Parser::new(source).next_item().is_err(), "{source}");
        }
    }

    #[test]
    fn glibc_alloc_align_validates_one_existing_fixed_argument() {
        let source = "void *aligned_alloc(unsigned long align, unsigned long bytes) __attribute__((__alloc_align__(1)));";
        let Some(ExternalItem::Declaration(decl)) =
            Parser::new(source).next_item().unwrap() else {panic!("function expected")};
        assert_eq!(decl.name, "aligned_alloc");
        for source in [
            "void *f(unsigned long n) __attribute__((alloc_align(0)));",
            "void *f(unsigned long n) __attribute__((alloc_align(2)));",
            "void *f(unsigned long n) __attribute__((alloc_align(x)));",
            "void *f(unsigned long n) __attribute__((alloc_align(1, 1)));",
            "void *f(unsigned long n) __attribute__((alloc_align(1,)));",
        ] {
            assert!(Parser::new(source).next_item().is_err(), "{source}");
        }
    }

    #[test]
    fn file_scope_declarator_lists_stream_in_source_order() {
        let src = "float value, fixed, floated; int *p, a[3]; int x=1, y=2;";
        let mut parser = Parser::new(src);
        let mut names = Vec::new();
        let mut entries = Vec::new();
        while let Some(item) = parser.next_item().unwrap() {
            let ExternalItem::Declaration(decl) = item else {panic!("declaration expected");};
            names.push(decl.name.clone());
            entries.push(decl);
        }
        assert_eq!(names, ["value", "fixed", "floated", "p", "a", "x", "y"]);
        assert!(matches!(&entries[3].ty, Type::Pointer(_)));
        assert!(matches!(&entries[4].ty, Type::Array(_, _)));
        assert!(entries[5].init.is_some() && entries[6].init.is_some());
        assert!(entries[0].init.is_none());
    }

    #[test]
    fn file_scope_comma_typedefs_are_immediately_visible() {
        let src = "typedef int first_t, second_t; first_t x; second_t y;";
        let mut parser = Parser::new(src);
        let mut names = Vec::new();
        while let Some(item) = parser.next_item().unwrap() {
            match item {
                ExternalItem::Typedef(decl) => names.push(("typedef", decl.name)),
                ExternalItem::Declaration(decl) => names.push(("declaration", decl.name)),
                _ => panic!("unexpected item"),
            }
        }
        assert_eq!(names, [("typedef", "first_t".into()),
            ("typedef", "second_t".into()),
            ("declaration", "x".into()), ("declaration", "y".into())]);
    }

    #[test]
    fn file_scope_comma_storage_and_function_declarators() {
        let mut parser = Parser::new(
            "static int left, right; extern int a, b; int f(void), g(void);"
        );
        let mut entries = Vec::new();
        while let Some(item) = parser.next_item().unwrap() {
            let ExternalItem::Declaration(decl) = item else {panic!("declaration expected")};
            entries.push(decl);
        }
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].storage, StorageClass::Static);
        assert_eq!(entries[1].storage, StorageClass::Static);
        assert_eq!(entries[2].storage, StorageClass::Extern);
        assert_eq!(entries[3].storage, StorageClass::Extern);
        assert!(matches!(&entries[4].ty, Type::Function { .. }));
        assert!(matches!(&entries[5].ty, Type::Function { .. }));
    }

    #[test]
    fn file_scope_malformed_comma_declarators_fail_closed() {
        for source in [
            "float a,;",
            "int a,,b;",
            "typedef int A, B = 3;",
            "int a = 1, b = ;",
            "int a, 42;",
        ] {
            let mut parser = Parser::new(source);
            let mut failed = false;
            for _ in 0..8 {
                match parser.next_item() {
                    Err(_) => { failed = true; break; },
                    Ok(None) => break,
                    Ok(Some(_)) => {},
                }
            }
            assert!(failed, "invalid comma group unexpectedly accepted: {source}");
        }
    }

    #[test]
    fn comma_file_items_do_not_consume_following_function_body() {
        let source = "int a, b, c; int foo(void) { return b; } int d;";
        let mut parser = Parser::new(source);
        for expected in ["a", "b", "c"] {
            let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap()
            else {panic!("expected declaration");};
            assert_eq!(decl.name, expected);
        }
        let Some(ExternalItem::Function(function)) = parser.next_item().unwrap()
        else {panic!("function expected");};
        assert_eq!(function.name, "foo");
        let Some(ExternalItem::Declaration(decl)) = parser.next_item().unwrap()
        else {panic!("final declaration expected");};
        assert_eq!(decl.name, "d");
        assert!(parser.next_item().unwrap().is_none());
    }

}
