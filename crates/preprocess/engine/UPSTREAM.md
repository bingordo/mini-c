# Upstream attribution

The preprocessing engine and support modules in this crate derive from
[noname0310/rcc](https://github.com/noname0310/rcc) at
`aa7ba4115a986cd533965ae297de6490315c35cb`, declared MIT OR Apache-2.0 by
its upstream Cargo workspace. Mini-C maintains this fork in-tree. The source,
tests and attribution were moved from the former `vendor/rcc_*` packages.

| Source module | Original crate |
| --- | --- |
| Engine root and macro/directive/include modules | `rcc_preprocess` |
| `lexer` | `rcc_lexer` |
| `diagnostics` | `rcc_errors` |
| `session` | `rcc_session` |
| `session/target.rs` | `rcc_target` |
| `span` | `rcc_span` |

Mini-C-specific changes include streaming source windows, macro spelling and
invocation provenance, GNU dollar identifiers, C17 version predefines,
warning-policy fixes, and shared byte-preserving source decoding. The former
`rcc_data_structures` package was removed in favor of direct `rustc-hash`
imports. Do not replace these sources with upstream blindly: run the full
engine, GCC/Clang, MCPP, hosted-header, and streaming regression suites.

## Prior per-crate provenance notes

### rcc_errors

Vendored from noname0310/rcc at aa7ba4115a986cd533965ae297de6490315c35cb (crates/rcc_errors).
Upstream license: MIT OR Apache-2.0, as declared by its workspace.
Manifest dependencies are explicit so downstream Cargo workspaces use the same local rcc types. Mini-C clarifies promoted warning code identity and completes two missing warning policy records, and anchors positioned policy on the primary label.

### rcc_lexer

Runtime source copy of crates/rcc_lexer from
https://github.com/noname0310/rcc at aa7ba4115a986cd533965ae297de6490315c35cb,
declared MIT OR Apache-2.0 in the upstream Cargo workspace.

Mini-C changes only the ASCII identifier-start/continue predicates to
accept GNU C dollar identifiers. The same lexer handles source tokens,
macro arguments and token pasting. UCN constraints are unchanged.
The other rcc crates remain pinned to the same upstream revision; both
the adapter and vendored preprocessor must use this same lexer package.
Run Mini-C's internal CPP differential and streaming tests before updating.

### rcc_preprocess

This directory contains a narrow source copy of the rcc_preprocess crate
from https://github.com/noname0310/rcc at
aa7ba4115a986cd533965ae297de6490315c35cb, originally
licensed MIT OR Apache-2.0 according to its Cargo.toml.

The lexer also has a narrow source copy in ../rcc_lexer for GNU dollar
identifiers; the session and source maps are locally maintained from the same
upstream revision. The former rcc_data_structures crate only re-exported
rustc-hash collections used here; those imports now use rustc-hash directly.

Mini-C patches src/expand.rs to track macro invocation location separately
from the spelling span through token substitution, rescanning and builtins.
The original spelling spans must remain untouched so #/## keep their C99
semantics. See docs/Internal_CPP_Prototype.md and issue #12.

Macro definitions are shared immutably through the table, and expand.rs
checks function-like invocation eligibility against the borrowed definition
and lookahead token before taking a shared definition or allocating a trace
frame. Bare function-like macro names therefore keep their original tokens
and spans without copying replacement bodies. See issue #499.

Mini-C uses the shared mini-c-syntax::source_charset decoder via
src/source_charset.rs so root and included files decode with the same
GCC-compatible, byte-preserving input charset policy. Non-UTF-8 bytes in comments and literals are
preserved as private-use escape characters instead of rejecting the header; bytes in
token position are still diagnosed by the lexer. See issue #10642.

Do not replace this copy with upstream blindly: run the direct/macro-wrapped
__LINE__/__FILE__, #line and GCC/Clang differential suite first.

### rcc_span

Vendored from noname0310/rcc at aa7ba4115a986cd533965ae297de6490315c35cb (crates/rcc_span).
Upstream license: MIT OR Apache-2.0, as declared by its workspace.
Mini-C adds sparse source retention for the streaming preprocessor, retaining original file IDs and byte offsets.

### rcc_session

Vendored from noname0310/rcc at aa7ba4115a986cd533965ae297de6490315c35cb (crates/rcc_session).
Upstream license: MIT OR Apache-2.0, as declared by its workspace.
Mini-C maintains this as a preprocessing-only session; unused upstream parser, optimizer, linker and dependency-output options were removed. The target types and their tests are now in src/target.rs, copied from upstream crates/rcc_target at the same revision (MIT OR Apache-2.0).
Mini-C adds `LanguageStandard::C17` (`201710L`) alongside upstream C99/C11 so accepted `-std=c17`/`-std=c18` spellings expose the matching predefined version.
