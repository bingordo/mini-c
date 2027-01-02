//! `rcc_session`: compilation-wide state (options, source map, diagnostics).
//!
//! Owns the state used by the preprocessing engine:
//! - an [`Options`] bundle parsed from CLI/args,
//! - a [`rcc_span::SourceMap`] holding every loaded file,
//! - a [`rcc_errors::Handler`] accepting diagnostics.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub use rcc_errors::WarningConfig;
use rcc_errors::{CaptureEmitter, Handler, StderrEmitter};
use rcc_span::{Interner, SourceMap};
pub mod target;
pub use target::{
    Arch, DataModel, Endianness, Environment, Os, TargetError, TargetInfo, TargetTriple,
};

/// C language standard mode selected by `-std=...`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum LanguageStandard {
    /// ISO C99 (`__STDC_VERSION__ == 199901L`).
    #[default]
    C99,
    /// ISO C11 (`__STDC_VERSION__ == 201112L`).
    C11,
    /// ISO C17/C18 (`__STDC_VERSION__ == 201710L`).
    C17,
}

impl LanguageStandard {
    /// Value exposed by the predefined `__STDC_VERSION__` macro.
    #[must_use]
    pub const fn stdc_version_macro(self) -> &'static str {
        match self {
            Self::C99 => "199901L",
            Self::C11 => "201112L",
            Self::C17 => "201710L",
        }
    }
}

/// Options used by the preprocessing engine.
#[derive(Clone, Debug)]
pub struct Options {
    /// `-I` include paths.
    pub include_paths: Vec<PathBuf>,
    /// `-isystem` and target-default system include paths.
    pub system_include_paths: Vec<PathBuf>,
    /// Resolve target-default system include roots lazily when include search
    /// paths are actually consulted. Callers such as `-nostdinc` leave false.
    pub auto_system_include_paths: bool,
    /// Optional system root used to derive target-default include paths.
    pub sysroot: Option<PathBuf>,
    /// Command-line `-D` macro definitions: `(name, value)`.
    pub cli_defines: Vec<(String, Option<String>)>,
    /// Command-line `-U` macro undefines, applied after `-D` and predefined macros.
    pub cli_undefines: Vec<String>,
    /// Target-specific data model and predefined-macro metadata.
    pub target: TargetInfo,
    /// Selected ISO C language standard.
    pub language_standard: LanguageStandard,
    /// Warning filtering and promotion policy.
    pub warning_config: WarningConfig,
    /// Hosted-mode compatibility setting retained for include resolver tests.
    pub linux_gnu_hosted: bool,
    /// Enable the GNU `, ## __VA_ARGS__` comma-elision extension.
    ///
    /// When a variadic function-like macro is invoked with zero
    /// trailing arguments and its replacement list contains the token
    /// sequence `,`-`##`-`__VA_ARGS__`, GCC / Clang drop the comma
    /// together with the empty `__VA_ARGS__`. This is a popular
    /// extension but not part of C99; turning it on here opts in.
    /// Off by default — the strict C99 behaviour is to expand
    /// `__VA_ARGS__` to empty and leave the comma in place.
    pub gnu_va_args_elision: bool,
    /// Enable permissive macro redefinition (GNU extension).
    ///
    /// When `true`, a non-identical redefinition of a macro that
    /// preserves the *kind* (object-like ↔ object-like, or
    /// function-like with the same arity and variadicity) is
    /// downgraded from E0022 (error) to W0006 (warning), and the
    /// new definition replaces the old one. Off by default.
    pub gnu_permissive_redefinition: bool,
    /// Enable the GNU `args...` named-variadic extension.
    ///
    /// When `true`, `parse_function_like_signature` accepts a final
    /// `IDENT...` (identifier immediately followed by `...`) as a
    /// named variadic parameter. In the replacement list, uses of
    /// that identifier resolve to the variadic argument slot. Off
    /// by default.
    pub gnu_named_variadic: bool,
    /// Enable permissive token-paste across pp-number boundaries.
    ///
    /// When `true`, if `##` concatenation re-lexes to multiple tokens
    /// but the combined text forms a valid pp-number, the paste
    /// succeeds as a single pp-number token instead of emitting
    /// E0025. Off by default.
    pub gnu_permissive_paste: bool,

    /// Enable `#pragma pack(push, N)` / `#pragma pack(pop)` record packing.
    ///
    /// GCC and MSVC use this pragma family to alter subsequent record layout.
    /// rcc lowers supported `pack(push,1)` regions into an explicit packed
    /// record attribute in the preprocessor so later phases do not need a
    /// source-span side table.
    pub gnu_pragma_pack: bool,
    /// Enable common GNU builtin libc aliases and predefined scalar limits.
    ///
    /// Controls the GNU compatibility macro set; parser and semantic
    /// policies are owned by Mini-C.
    pub gnu_builtin_libcalls: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            include_paths: Vec::new(),
            system_include_paths: Vec::new(),
            auto_system_include_paths: false,
            sysroot: None,
            cli_defines: Vec::new(),
            cli_undefines: Vec::new(),
            target: TargetInfo::baseline(),
            language_standard: LanguageStandard::default(),
            warning_config: WarningConfig::default(),
            linux_gnu_hosted: false,
            gnu_va_args_elision: false,
            gnu_permissive_redefinition: false,
            gnu_named_variadic: false,
            gnu_permissive_paste: false,
            gnu_pragma_pack: false,
            gnu_builtin_libcalls: false,
        }
    }
}

/// One source-file prerequisite discovered during preprocessing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceDependency {
    /// Header path that was resolved and loaded.
    pub path: PathBuf,
    /// True when the include used the `<...>` system-header form.
    pub system: bool,
}

/// Compilation-wide state. Usually passed `&mut` down the pipeline.
pub struct Session {
    /// Parsed CLI options.
    pub opts: Options,
    /// All loaded source files (shared with the diagnostic emitter).
    pub source_map: Arc<RwLock<SourceMap>>,
    /// Symbol interner (identifiers + string literals).
    pub interner: Interner,
    /// Diagnostic sink.
    pub handler: Handler,
    /// Headers resolved by preprocessing, in encounter order.
    pub source_dependencies: Arc<RwLock<Vec<SourceDependency>>>,
    /// In-memory files used by tests and fuzz targets.
    virtual_files: Arc<RwLock<HashMap<PathBuf, Arc<str>>>>,
}

impl Session {
    /// Build a session that prints diagnostics to stderr.
    pub fn new(opts: Options) -> Self {
        let sm = Arc::new(RwLock::new(SourceMap::new()));
        let mut handler = Handler::with_emitter(Box::new(StderrEmitter::new(sm.clone())));
        handler.set_warning_config(opts.warning_config.clone());
        Self {
            opts,
            source_map: sm.clone(),
            interner: Interner::new(),
            handler,
            source_dependencies: Arc::new(RwLock::new(Vec::new())),
            virtual_files: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Build a session with a user-supplied `Handler`. Used by tests.
    pub fn with_handler(opts: Options, mut handler: Handler) -> Self {
        handler.set_warning_config(opts.warning_config.clone());
        Self {
            source_map: Arc::new(RwLock::new(SourceMap::new())),
            opts,
            interner: Interner::new(),
            handler,
            source_dependencies: Arc::new(RwLock::new(Vec::new())),
            virtual_files: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Build a test session wired to a [`CaptureEmitter`].
    ///
    /// Returns `(Session, CaptureEmitter)` so tests can emit diagnostics
    /// through the session and then inspect them via the capture handle.
    pub fn for_test() -> (Self, CaptureEmitter) {
        let sm = Arc::new(RwLock::new(SourceMap::new()));
        let cap = CaptureEmitter::new();
        let handler = Handler::with_emitter(Box::new(cap.clone()));
        let sess = Self {
            opts: Options::default(),
            source_map: sm,
            interner: Interner::new(),
            handler,
            source_dependencies: Arc::new(RwLock::new(Vec::new())),
            virtual_files: Arc::new(RwLock::new(HashMap::new())),
        };
        (sess, cap)
    }

    /// Register an in-memory file under `path`.
    ///
    /// This is deliberately session-local rather than a global hook:
    /// fuzz targets and tests can synthesize small include trees while
    /// production driver paths keep using the host filesystem.
    pub fn add_virtual_file(&self, path: PathBuf, src: Arc<str>) {
        self.virtual_files.write().unwrap().insert(path, src);
    }

    /// Return `true` when `path` names a session-local virtual file.
    pub fn has_virtual_file(&self, path: &Path) -> bool {
        self.virtual_files.read().unwrap().contains_key(path)
    }

    /// Load a source file from the virtual layer first, then disk.
    ///
    /// The returned file is always registered in the [`SourceMap`], so
    /// downstream diagnostics can render spans exactly as they do for
    /// ordinary files.
    pub fn load_source_file(&self, path: &Path) -> std::io::Result<rcc_span::FileId> {
        if let Some(src) = self.virtual_files.read().unwrap().get(path).cloned() {
            return Ok(self.source_map.write().unwrap().add_file(path.to_path_buf(), src));
        }
        self.source_map.write().unwrap().load_file(path)
    }

    /// Record a source dependency resolved by the preprocessor.
    pub fn record_source_dependency(&self, path: PathBuf, system: bool) {
        self.source_dependencies.write().unwrap().push(SourceDependency { path, system });
    }

    /// Return source dependencies in encounter order.
    pub fn source_dependencies(&self) -> Vec<SourceDependency> {
        self.source_dependencies.read().unwrap().clone()
    }
}
