//! Macro table, macro definitions, and the *hide set* tracked per expansion.

use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

/// Canonical spelling of the variadic pseudo-parameter.
///
/// C99 §6.10.3p5 reserves the identifier `__VA_ARGS__` for use as a
/// stand-in for the trailing comma-separated arguments of a variadic
/// function-like macro. The expander interns this string once per
/// run and compares body identifiers against the resulting
/// [`crate::span::Symbol`] to decide whether to substitute the variadic
/// slot or (outside a variadic body) emit E0026.
pub const VA_ARGS_NAME: &str = "__VA_ARGS__";
use crate::diagnostics::{
    codes::{E0022, E0027, W0006},
    Diagnostic, Label, Level,
};
use crate::lexer::PpToken;
use crate::span::{Interner, SourceMap, Span, Symbol};

/// Canonical identifier identity, independent of UCN escape length/case
/// and physical line splices. Keep the original token span for stringizing,
/// diagnostic text and replacement-list spelling comparisons.
pub(crate) fn identifier_spelling(text: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if !text.contains('\\') && !text.contains("??") {
        return Cow::Borrowed(text);
    }
    let logical = crate::lexer::strip_line_splices(text);
    let mut result = String::with_capacity(logical.len());
    let mut rest = logical.as_str();
    while !rest.is_empty() {
        let digits = if rest.starts_with("\\u") { 4 }
            else if rest.starts_with("\\U") { 8 }
            else { 0 };
        if digits != 0 {
            if let Some(hex) = rest.get(2..2 + digits) {
                if hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    if let Some(ch) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
                        // The lexer diagnoses invalid UCNs. Never alias a
                        // forbidden escape to an ordinary ASCII identifier.
                        if ch as u32 >= 0xA0 {
                            result.push(ch);
                            rest = &rest[2 + digits..];
                            continue;
                        }
                    }
                }
            }
        }
        let ch = rest.chars().next().expect("nonempty identifier spelling");
        result.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    Cow::Owned(result)
}


/// Dynamic built-in macros whose replacement depends on the use site
/// (C99 §6.10.8p1). Static predefined macros (`__STDC__`,
/// `__STDC_VERSION__`, `__STDC_HOSTED__`, `__DATE__`, `__TIME__`) are
/// modelled as ordinary [`MacroKind::ObjectLike`] definitions installed
/// at preprocessor start-up — their replacement lists are frozen at
/// that moment and thereafter expanded like any user `#define`. Only
/// use-site-varying ones need a sentinel kind.
///
/// `__func__` is explicitly **not** in this enum: it is not a macro at
/// all but a C99 §6.4.2.2 predeclared identifier, materialised by the
/// parser (phase 7) when entering each function-definition body. The
/// preprocessor treats `__func__` as any other identifier.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BuiltinMacro {
    /// `__FILE__` — expands to a narrow string literal naming the
    /// current source file (C99 §6.10.8p1).
    File,
    /// `__LINE__` — expands to a decimal pp-number giving the current
    /// presumed physical line number (C99 §6.10.8p1).
    Line,
    /// `__COUNTER__` — GCC/Clang extension expanding to a monotonic
    /// decimal pp-number unique within the translation unit.
    Counter,
}

/// Object-like vs function-like distinction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MacroKind {
    /// `#define NAME replacement`
    ObjectLike,
    /// `#define NAME(params) replacement`
    FunctionLike {
        /// Formal parameter names (in declaration order).
        params: Vec<Symbol>,
        /// Whether the parameter list ends with `...`.
        variadic: bool,
        /// GNU extension: when the variadic `...` was written as
        /// `IDENT...`, this holds the named parameter symbol so the
        /// expander can substitute uses of that name with the
        /// variadic argument slot (instead of `__VA_ARGS__`).
        named_variadic: Option<Symbol>,
    },
    /// A dynamic built-in whose replacement is synthesised by
    /// [`crate::expand::Expander`] at every use site. The empty `body`
    /// on such a [`MacroDef`] is ignored by the expander.
    Builtin(BuiltinMacro),
}

/// A single macro definition.
#[derive(Clone, Debug)]
pub struct MacroDef {
    /// Macro name.
    pub name: Symbol,
    /// Object-like vs function-like.
    pub kind: MacroKind,
    /// Replacement-list tokens.
    pub body: Vec<PpToken>,
    /// Where it was defined.
    pub def_span: Span,
    /// True for C99 §6.10.8 predefined macros (and any implementation-
    /// supplied ones); such entries reject `#undef` or a changed
    /// definition. Identical implementation-defined static macros can
    /// be repeated by hosted headers, unlike the protected standard
    /// predefined names of §6.10.8p2. CLI `-D` flags and user
    /// `#define`s install entries with this flag cleared.
    pub is_predefined: bool,
}

/// Per-expansion set of macro names that must not be re-expanded; this is
/// the classical Prosser *hide set*.
pub type HideSet = FxHashSet<Symbol>;

/// Name -> definition table. Later passes (conditional `#undef`) may remove entries.
#[derive(Default, Debug)]
pub struct MacroTable {
    map: FxHashMap<Symbol, Arc<MacroDef>>,
}

impl MacroTable {
    /// Define or redefine a macro. C99 §6.10.3p2: redefinition must match.
    pub fn define(&mut self, def: MacroDef) {
        self.map.insert(def.name, Arc::new(def));
    }

    /// Remove a definition. Returns whether it existed. Callers that
    /// must honour the C99 §6.10.8p2 "no `#undef` of a predefined
    /// macro" rule should go through [`undef_user`] instead.
    pub fn undef(&mut self, name: Symbol) -> bool {
        self.map.remove(&name).is_some()
    }

    /// Look up a definition.
    pub fn get(&self, name: Symbol) -> Option<&MacroDef> {
        self.map.get(&name).map(Arc::as_ref)
    }

    /// Borrow a definition through a shared handle so expansion can keep
    /// the immutable replacement list alive while mutating expander state.
    pub(crate) fn get_shared(&self, name: Symbol) -> Option<Arc<MacroDef>> {
        self.map.get(&name).cloned()
    }

    /// Whether a macro with this name is currently defined.
    ///
    /// Used by the include-guard fast-path (task 04-04): on a repeat
    /// `#include`, the preprocessor checks `is_defined(guard_sym)` to
    /// decide whether the body would expand to nothing under `#ifndef
    /// guard_sym`. Once task 04-06 wires real `#define` processing
    /// this becomes the authoritative predicate for `#ifdef`/`#ifndef`
    /// as well.
    pub fn is_defined(&self, name: Symbol) -> bool {
        self.map.contains_key(&name)
    }

    /// Iterate every definition.
    pub fn iter(&self) -> impl Iterator<Item = &MacroDef> {
        self.map.values().map(Arc::as_ref)
    }
}

/// Install a `#define` (object-like **or** function-like) in
/// `macros`, enforcing C99 §6.10.3p1's "benign redefinition" rule.
///
/// - No existing definition → insert and return `Ok(())`.
/// - Existing definition that is *identical* to the new one →
///   silently accept (no insert required — the entries are
///   interchangeable) and return `Ok(())`.
/// - Existing definition that *differs* from the new one → return an
///   E0022 diagnostic with primary label on the new definition and a
///   secondary label on the previous one; the new definition still
///   replaces the old one so error recovery does not cascade through
///   later directives that depend on the latest spelling.
///
/// Two definitions are identical iff their
/// [`MacroKind`] values match exactly (object-like vs function-like;
/// same parameter names in the same order; same variadicity) **and**
/// their replacement lists have the same token count, ordering,
/// spellings (as source slices), and whitespace separation between
/// tokens. Whitespace counts from
/// [`PpToken::leading_ws`](crate::lexer::PpToken::leading_ws) so that
/// `#define X 1+2` and `#define X 1 + 2` are correctly distinguished.
/// `source_map` provides the text for spelling comparison; `interner`
/// resolves the macro name for diagnostic messages.
///
/// `permissive_redefinition` enables the GNU extension: when `true`,
/// a non-identical redefinition is accepted with a W0006 warning
/// instead of E0022, and the new definition replaces the old.
/// This matches gcc/clang's permissive default.
pub fn define_macro(
    def: MacroDef,
    macros: &mut MacroTable,
    source_map: &SourceMap,
    interner: &Interner,
    permissive_redefinition: bool,
) -> Result<Option<Diagnostic>, Diagnostic> {
    if let Some(existing) = macros.get(def.name) {
        if existing.is_predefined {
            // C99 protects the standard-defined names, not every
            // implementation-supplied target definition. Hosted headers
            // may repeat the latter verbatim (e.g. integer constructors).
            // Accept only an identical static definition and keep its
            // predefined flag; explicit undef permits a later definition.
            let protected = protected_predefined(existing, interner);
            if !protected && definitions_equivalent(existing, &def, source_map) {
                return Ok(None);
            }
            return Err(predefined_tamper_diagnostic(
                existing,
                def.def_span,
                def.name,
                interner,
                PredefinedOp::Define,
            ));
        }
        if definitions_equivalent(existing, &def, source_map) {
            return Ok(None);
        }
        if permissive_redefinition {
            let warning = permissive_redefinition_warning(existing, &def, interner);
            macros.define(def);
            return Ok(Some(warning));
        }
        let diagnostic = redefinition_diagnostic(existing, &def, interner);
        macros.define(def);
        return Err(diagnostic);
    }
    macros.define(def);
    Ok(None)
}

/// Which directive is tampering with a predefined macro.
#[derive(Copy, Clone, Debug)]
enum PredefinedOp {
    Define,
    Undef,
}

fn protected_predefined(def: &MacroDef, interner: &Interner) -> bool {
    let name = interner.get(def.name);
    def.is_predefined && (name.starts_with("__STDC")
        || matches!(name, "__DATE__" | "__TIME__")
        || matches!(&def.kind, MacroKind::Builtin(_)))
}

/// Remove a macro, protecting standard and dynamic predefined names
/// under C99 §6.10.8p2. Implementation-defined static target macros
/// may be explicitly undefined and subsequently redefined. Returns
/// `Ok(true)` when the entry existed and was removed, `Ok(false)` for
/// `#undef` of a name that is not currently defined (which is
/// explicitly legal per §6.10.5p2).
pub fn undef_user(
    name: Symbol,
    directive_span: Span,
    macros: &mut MacroTable,
    interner: &Interner,
) -> Result<bool, Diagnostic> {
    if let Some(existing) = macros.get(name) {
        if protected_predefined(existing, interner) {
            return Err(predefined_tamper_diagnostic(
                existing,
                directive_span,
                name,
                interner,
                PredefinedOp::Undef,
            ));
        }
    }
    Ok(macros.undef(name))
}

/// Back-compat alias retained while call sites migrate. Accepts any
/// [`MacroDef`] (object-like or function-like); new code should call
/// [`define_macro`] directly.
#[doc(hidden)]
pub fn define_object_like(
    def: MacroDef,
    macros: &mut MacroTable,
    source_map: &SourceMap,
    interner: &Interner,
) -> Result<Option<Diagnostic>, Diagnostic> {
    define_macro(def, macros, source_map, interner, false)
}

/// Compare two definitions for C99 §6.10.3p1 "identical" status:
/// matching [`MacroKind`] (object-like vs function-like, including
/// parameter names in order and variadicity) plus identical
/// replacement lists per [`bodies_equivalent`].
pub(crate) fn definitions_equivalent(
    a: &MacroDef,
    b: &MacroDef,
    source_map: &SourceMap,
) -> bool {
    if a.kind != b.kind {
        return false;
    }
    bodies_equivalent(&a.body, &b.body, source_map)
}

/// Stable, content-based digest of one macro definition.
///
/// Text spans and source locations are deliberately excluded: recursive
/// include detection compares whether the *semantic* macro table state changed
/// between an active header entry and a re-entry, so identical redefinitions
/// at different source positions must hash identically.
pub(crate) fn definition_digest(def: &MacroDef, source_map: &SourceMap) -> [u64; 2] {
    [
        definition_digest_with_tag(def, source_map, 0x41),
        definition_digest_with_tag(def, source_map, 0x9e),
    ]
}

fn definition_digest_with_tag(
    def: &MacroDef,
    source_map: &SourceMap,
    tag: u8,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut hasher);
    def.name.hash(&mut hasher);
    def.is_predefined.hash(&mut hasher);
    match &def.kind {
        MacroKind::ObjectLike => {
            0u8.hash(&mut hasher);
        }
        MacroKind::FunctionLike { params, variadic, named_variadic } => {
            1u8.hash(&mut hasher);
            params.hash(&mut hasher);
            variadic.hash(&mut hasher);
            named_variadic.hash(&mut hasher);
        }
        MacroKind::Builtin(builtin) => {
            2u8.hash(&mut hasher);
            match builtin {
                BuiltinMacro::File => 0u8,
                BuiltinMacro::Line => 1u8,
                BuiltinMacro::Counter => 2u8,
            }
            .hash(&mut hasher);
        }
    }
    def.body.len().hash(&mut hasher);
    for (index, token) in def.body.iter().enumerate() {
        token.kind.hash(&mut hasher);
        token.at_line_start.hash(&mut hasher);
        if index != 0 {
            token.leading_ws.hash(&mut hasher);
        }
        token_text(token, source_map).hash(&mut hasher);
    }
    hasher.finish()
}

/// Check whether two macro kinds are the "same shape" for the GNU
/// permissive-redefinition extension: object ↔ object, or
/// Compare two replacement-lists for C99 §6.10.3p1 "identical" status.
///
/// Token kinds, source spellings, and leading-whitespace flags are all
/// compared pairwise; whitespace *quantity* is irrelevant (the lexer
/// already collapses horizontal whitespace into a single `leading_ws`
/// bit per token).
fn bodies_equivalent(a: &[PpToken], b: &[PpToken], source_map: &SourceMap) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for (index, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        if x.kind != y.kind {
            return false;
        }
        // Only whitespace between replacement-list tokens matters;
        // whitespace before the first token is outside that separation.
        if index != 0 && x.leading_ws != y.leading_ws {
            return false;
        }
        if token_text(x, source_map) != token_text(y, source_map) {
            return false;
        }
    }
    true
}

fn token_text<'a>(tok: &PpToken, source_map: &'a SourceMap) -> &'a str {
    source_map.file(tok.span.file)
        .source_slice(tok.span.lo.0 as usize..tok.span.hi.0 as usize).expect("live macro span")
}

fn predefined_tamper_diagnostic(
    existing: &MacroDef,
    directive_span: Span,
    name: Symbol,
    interner: &Interner,
    op: PredefinedOp,
) -> Diagnostic {
    let name_str = interner.get(name);
    let (message, primary_label) = match op {
        PredefinedOp::Define => (
            format!("cannot redefine predefined macro `{name_str}`"),
            "redefinition attempted here",
        ),
        PredefinedOp::Undef => {
            (format!("cannot `#undef` predefined macro `{name_str}`"), "`#undef` attempted here")
        }
    };
    Diagnostic {
        level: Level::Error,
        code: Some(E0027),
        message,
        labels: vec![
            Label { span: directive_span, message: primary_label.into(), primary: true },
            Label { span: existing.def_span, message: "predefined here".into(), primary: false },
        ],
        notes: vec!["C99 §6.10.8p2: the predefined macros listed in §6.10.8 \
             shall not be the subject of a `#define` or `#undef` \
             preprocessing directive"
            .into()],
        help: vec!["rename your macro so it does not collide with a \
             predefined identifier"
            .into()],
    }
}

fn redefinition_diagnostic(
    previous: &MacroDef,
    current: &MacroDef,
    interner: &Interner,
) -> Diagnostic {
    let name = interner.get(current.name);
    Diagnostic {
        level: Level::Error,
        code: Some(E0022),
        message: format!("macro `{name}` redefined with a different body"),
        labels: vec![
            Label { span: current.def_span, message: "new definition here".into(), primary: true },
            Label {
                span: previous.def_span,
                message: "previous definition here".into(),
                primary: false,
            },
        ],
        notes: vec!["C99 §6.10.3p1 requires the replacement list to be \
             identical in token count, ordering, spelling, and \
             whitespace separation"
            .into()],
        help: vec!["use `#undef` before redefining with a different body".into()],
    }
}

fn permissive_redefinition_warning(
    previous: &MacroDef,
    current: &MacroDef,
    interner: &Interner,
) -> Diagnostic {
    let name = interner.get(current.name);
    Diagnostic {
        level: Level::Warning,
        code: Some(W0006),
        message: format!("macro `{name}` redefined with a different body (permissive)"),
        labels: vec![
            Label { span: current.def_span, message: "new definition here".into(), primary: true },
            Label {
                span: previous.def_span,
                message: "previous definition here".into(),
                primary: false,
            },
        ],
        notes: vec!["GNU extension: same-kind redefinition accepted as a warning".into()],
        help: vec!["use `#undef` before redefining with a different body".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::tokenize;
    use crate::span::BytePos;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// Tokenise the replacement list *only* from a `#define NAME <body>`
    /// source — i.e. everything after `NAME ` up to (but excluding) the
    /// trailing newline, in that file's `SourceMap` entry.
    ///
    /// Returns `(source_map, FileId, name_symbol, body_tokens,
    /// def_span)` ready to feed to [`define_object_like`].
    fn seed_define(
        source_map: &mut SourceMap,
        interner: &mut Interner,
        name_str: &str,
        src: &str,
    ) -> MacroDef {
        let id = source_map.add_file(PathBuf::from(format!("<{name_str}>")), Arc::from(src));
        let tokens: Vec<PpToken> = tokenize(id, src).collect();
        // Skip `#`, `define`, NAME; stop at the first `Newline`.
        let mut body = Vec::new();
        let mut iter = tokens.into_iter();
        // Drop `#`
        iter.next();
        // Drop `define`
        iter.next();
        // Drop NAME
        iter.next();
        for tok in iter {
            if tok.kind == crate::lexer::PpTokenKind::Newline {
                break;
            }
            body.push(tok);
        }
        let file_len = src.len() as u32;
        let def_span = Span::new(id, BytePos(0), BytePos(file_len));
        MacroDef {
            name: interner.intern(name_str),
            kind: MacroKind::ObjectLike,
            body,
            def_span,
            is_predefined: false,
        }
    }

    #[test]
    fn first_definition_is_inserted() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();
        let def = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        let sym = interner.intern("FOO");

        define_object_like(def, &mut macros, &sm, &interner).expect("fresh define must succeed");

        let stored = macros.get(sym).expect("FOO must be registered");
        assert!(matches!(stored.kind, MacroKind::ObjectLike));
        assert_eq!(stored.body.len(), 1, "`42` is one pp-number");
        assert_eq!(token_text(&stored.body[0], &sm), "42");
    }

    #[test]
    fn redefinition_with_identical_body_is_benign() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let first = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        define_object_like(first, &mut macros, &sm, &interner).unwrap();

        let second = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        define_object_like(second, &mut macros, &sm, &interner)
            .expect("identical replacement-list must be accepted");
    }

    #[test]
    fn redefinition_with_different_body_is_e0022() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let first = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        let first_span = first.def_span;
        define_object_like(first, &mut macros, &sm, &interner).unwrap();

        let second = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 43\n");
        let second_span = second.def_span;
        let diag = define_object_like(second, &mut macros, &sm, &interner)
            .expect_err("different body must be rejected");

        assert_eq!(diag.code, Some(E0022));
        assert_eq!(diag.labels.len(), 2, "both defs must be labelled");
        let primary =
            diag.labels.iter().find(|l| l.primary).expect("new definition is the primary label");
        let secondary = diag
            .labels
            .iter()
            .find(|l| !l.primary)
            .expect("previous definition is a secondary label");
        assert_eq!(primary.span, second_span, "primary must point at the redefinition");
        assert_eq!(secondary.span, first_span, "secondary must point at the original");
    }

    #[test]
    fn redefinition_with_whitespace_only_difference_is_diagnosed() {
        // `1+2` vs `1 + 2` differ in whitespace separation per §6.10.3p1.
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let a = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 1+2\n");
        define_object_like(a, &mut macros, &sm, &interner).unwrap();

        let b = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 1 + 2\n");
        let diag = define_object_like(b, &mut macros, &sm, &interner)
            .expect_err("whitespace-separation difference must be rejected");
        assert_eq!(diag.code, Some(E0022));
    }

    #[test]
    fn undef_removes_definition() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let def = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        let sym = def.name;
        define_object_like(def, &mut macros, &sm, &interner).unwrap();
        assert!(macros.is_defined(sym));

        assert!(macros.undef(sym), "undef of a defined macro must return true");
        assert!(!macros.is_defined(sym));
    }

    #[test]
    fn undef_unknown_name_is_not_an_error() {
        // C99 §6.10.5p2: `#undef` of a name that is not currently
        // defined has no effect and is NOT a diagnosable error. The
        // `bool` return is a convenience signal for callers, not an
        // error flag.
        let mut macros = MacroTable::default();
        let mut interner = Interner::new();
        let sym = interner.intern("NEVER_DEFINED");
        assert!(!macros.undef(sym), "undef of an undefined macro returns false silently");
    }

    #[test]
    fn undef_then_redefine_with_different_body_is_ok() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let a = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        let sym = a.name;
        define_object_like(a, &mut macros, &sm, &interner).unwrap();
        macros.undef(sym);

        let b = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 43\n");
        define_object_like(b, &mut macros, &sm, &interner)
            .expect("after #undef, any body is fresh again");
        assert_eq!(token_text(&macros.get(sym).unwrap().body[0], &sm), "43");
    }

    // ── Function-like benign-redefinition tests (task 04-07) ────────

    /// Build a function-like [`MacroDef`] directly without going
    /// through the directive parser; used by the tests below to keep
    /// the coverage of [`define_macro`] self-contained.
    fn seed_fn_define(
        source_map: &mut SourceMap,
        interner: &mut Interner,
        name_str: &str,
        params: &[&str],
        variadic: bool,
        src: &str,
    ) -> MacroDef {
        let id = source_map.add_file(PathBuf::from(format!("<{name_str}>")), Arc::from(src));
        let tokens: Vec<PpToken> = tokenize(id, src).collect();
        // Tokens after `#`, `define`, NAME, `(`, params…, `)` up to newline.
        let mut body = Vec::new();
        let mut iter = tokens.into_iter().peekable();
        // `#`, `define`, NAME
        iter.next();
        iter.next();
        iter.next();
        // `(` and everything up to matching `)`
        assert!(
            matches!(iter.next(), Some(t) if matches!(t.kind, crate::lexer::PpTokenKind::Punct(crate::lexer::Punct::LParen)))
        );
        for tok in iter.by_ref() {
            if matches!(tok.kind, crate::lexer::PpTokenKind::Punct(crate::lexer::Punct::RParen)) {
                break;
            }
        }
        for tok in iter {
            if tok.kind == crate::lexer::PpTokenKind::Newline {
                break;
            }
            body.push(tok);
        }
        let file_len = src.len() as u32;
        let def_span = Span::new(id, BytePos(0), BytePos(file_len));
        let param_syms = params.iter().map(|p| interner.intern(p)).collect();
        MacroDef {
            name: interner.intern(name_str),
            kind: MacroKind::FunctionLike { params: param_syms, variadic, named_variadic: None },
            body,
            def_span,
            is_predefined: false,
        }
    }

    #[test]
    fn function_like_benign_redefinition_is_silent() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let a = seed_fn_define(
            &mut sm,
            &mut interner,
            "MAX",
            &["a", "b"],
            false,
            "#define MAX(a,b) ((a)>(b)?(a):(b))\n",
        );
        define_macro(a, &mut macros, &sm, &interner, false).unwrap();

        let b = seed_fn_define(
            &mut sm,
            &mut interner,
            "MAX",
            &["a", "b"],
            false,
            "#define MAX(a,b) ((a)>(b)?(a):(b))\n",
        );
        define_macro(b, &mut macros, &sm, &interner, false)
            .expect("identical function-like redefinition must be benign");
    }

    #[test]
    fn function_like_redefinition_with_different_param_name_is_e0022() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let a = seed_fn_define(
            &mut sm,
            &mut interner,
            "MAX",
            &["a", "b"],
            false,
            "#define MAX(a,b) ((a)>(b)?(a):(b))\n",
        );
        define_macro(a, &mut macros, &sm, &interner, false).unwrap();

        // Rename parameter but keep an equivalent-looking body; the
        // §6.10.3p1 comparison demands identical parameter *names*.
        let b = seed_fn_define(
            &mut sm,
            &mut interner,
            "MAX",
            &["x", "b"],
            false,
            "#define MAX(x,b) ((x)>(b)?(x):(b))\n",
        );
        let diag = define_macro(b, &mut macros, &sm, &interner, false)
            .expect_err("parameter-name change must be rejected");
        assert_eq!(diag.code, Some(E0022));
    }

    #[test]
    fn function_like_vs_object_like_same_name_is_e0022() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        // Object-like FOO.
        let a = seed_define(&mut sm, &mut interner, "FOO", "#define FOO 42\n");
        define_macro(a, &mut macros, &sm, &interner, false).unwrap();

        // Function-like FOO with (allegedly) the same body. Kind
        // mismatch alone must trigger E0022.
        let b = seed_fn_define(&mut sm, &mut interner, "FOO", &[], false, "#define FOO() 42\n");
        let diag = define_macro(b, &mut macros, &sm, &interner, false)
            .expect_err("object-like vs function-like mismatch must be rejected");
        assert_eq!(diag.code, Some(E0022));
    }

    #[test]
    fn function_like_variadic_mismatch_is_e0022() {
        let mut sm = SourceMap::new();
        let mut interner = Interner::new();
        let mut macros = MacroTable::default();

        let a = seed_fn_define(&mut sm, &mut interner, "V", &[], false, "#define V() 0\n");
        define_macro(a, &mut macros, &sm, &interner, false).unwrap();

        let b = seed_fn_define(&mut sm, &mut interner, "V", &[], true, "#define V(...) 0\n");
        let diag = define_macro(b, &mut macros, &sm, &interner, false)
            .expect_err("variadic-ness mismatch must be rejected");
        assert_eq!(diag.code, Some(E0022));
    }
}
