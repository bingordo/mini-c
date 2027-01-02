//! `#include` header resolution (C99 §6.10.2).
//!
//! The search algorithm is intentionally simple and deterministic so the
//! driver surfaces predictable error messages:
//!
//! | Form            | Directories searched, in order                      |
//! |-----------------|-----------------------------------------------------|
//! | `#include "h"`  | current file directory, `-I`, the compiler's resource include root, then system paths |
//! | `#include <h>`  | `-I`, rcc's resource include root, then system paths |
//! | hosted Linux    | same order; `lib/rcc/include` is restricted to compiler-owned headers, not libc/POSIX shims |
//!
//! The first existing file on that path wins; no file-system readdir is
//! performed. A header whose string resolves to an absolute path bypasses
//! the search entirely. Higher-level concerns — include-guard caching
//! (task 04-04) and `#pragma once` (task 04-05) — are layered on top of
//! this resolver and are deliberately out of scope here.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::diagnostics::{codes::E0021, Diagnostic, Label, Level};
use crate::lexer::{PpToken, PpTokenKind, Punct};
use crate::session::{Arch, Environment, Options, Os, TargetInfo};
use crate::span::{FileId, Span};

use crate::guard::detect_guard_iter;
use crate::{IncludeOrigin, Preprocessor};

const MAX_INCLUDE_DEPTH: usize = 64;

/// A resolved header plus the search-list origin used for nested
/// `#include_next` directives.
struct ResolvedHeader {
    path: PathBuf,
    origin: IncludeOrigin,
}

/// Resolve `name` against C99 §6.10.2 search rules.
///
/// `name` is the header filename with the surrounding `"..."` / `<...>`
/// delimiters already stripped. `system = true` selects the `<...>` rule
/// (skip the current-file directory). `current_dir` is the directory
/// containing the source file that issued the `#include`; it is ignored
/// for the `<...>` form.
///
/// Returns the canonical on-disk path of the first matching file, or
/// `None` if no search entry resolves to an existing regular file.
///
/// Absolute paths are accepted verbatim (checked for existence), which
/// matches the behaviour of `gcc` and `clang` even though C99 does not
/// mandate it. Non-existent absolute paths still return `None`.
pub fn resolve_header(
    name: &str,
    system: bool,
    current_dir: &Path,
    include_paths: &[PathBuf],
) -> Option<PathBuf> {
    resolve_header_with(name, system, current_dir, include_paths, Path::is_file)
}

fn resolve_header_with_origin<F>(
    name: &str,
    system: bool,
    current_dir: &Path,
    include_paths: &[PathBuf],
    mut exists: F,
) -> Option<ResolvedHeader>
where
    F: FnMut(&Path) -> bool,
{
    let as_path = Path::new(name);
    if as_path.is_absolute() {
        return exists(as_path).then(|| ResolvedHeader {
            path: as_path.to_path_buf(), origin: IncludeOrigin::Start,
        });
    }

    if !system {
        let candidate = current_dir.join(as_path);
        if exists(&candidate) {
            return Some(ResolvedHeader { path: candidate, origin: IncludeOrigin::Start });
        }
    }

    for (index, dir) in include_paths.iter().enumerate() {
        let candidate = dir.join(as_path);
        if exists(&candidate) {
            return Some(ResolvedHeader {
                path: candidate,
                origin: IncludeOrigin::SearchPath { index, root: dir.clone() },
            });
        }
    }

    None
}

fn resolve_header_with<F>(
    name: &str,
    system: bool,
    current_dir: &Path,
    include_paths: &[PathBuf],
    exists: F,
) -> Option<PathBuf>
where
    F: FnMut(&Path) -> bool,
{
    resolve_header_with_origin(name, system, current_dir, include_paths, exists)
        .map(|resolved| resolved.path)
}

fn include_next_bound<'a>(
    origin: &'a IncludeOrigin,
    current_dir: &Path,
) -> (usize, PathBuf, Option<&'a Path>) {
    match origin {
        IncludeOrigin::Start => (0, current_dir.to_path_buf(), None),
        IncludeOrigin::SearchPath { index, root } => (
            index.saturating_add(1), root.clone(), Some(root.as_path()),
        ),
    }
}

fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Compiler-provided C header root.
///
/// This is deliberately part of the preprocessor, not the parser smoke tests:
/// once ordinary `#include` dispatch is active, standard headers must resolve
/// through the same path production users will exercise.
pub fn builtin_include_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("lib")
        .join("rcc")
        .join("include")
}

/// Complete include search path for system-header probes.
///
/// User `-I` entries come first so project-owned headers are never stolen by
/// rcc's resource directory. The compiler resource directory comes next because
/// headers such as `stddef.h`, `stdarg.h`, and `stdatomic.h` describe frontend
/// builtins and target lowering decisions. ABI-visible libc/POSIX/Linux headers
/// are intentionally not provided here; they must come from the host sysroot.
pub fn include_search_paths(user_paths: &[PathBuf], system_paths: &[PathBuf]) -> Vec<PathBuf> {
    let builtin = builtin_include_dir();
    let mut paths =
        Vec::with_capacity(user_paths.len() + system_paths.len() + usize::from(builtin.is_dir()));
    paths.extend(user_paths.iter().cloned());
    if builtin.is_dir() {
        paths.push(builtin);
    }
    paths.extend(system_paths.iter().cloned());
    paths
}

fn configured_include_search_paths(opts: &Options) -> Vec<PathBuf> {
    include_search_paths(&opts.include_paths, &opts.system_include_paths)
}

fn append_discovered_system_paths(opts: &Options, paths: &mut Vec<PathBuf>) {
    if !opts.auto_system_include_paths {
        return;
    }
    for path in discover_system_include_paths(&opts.target, opts.sysroot.as_deref()) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
}

/// Complete include search path for a compilation session.
///
/// The policy is intentionally the same for hosted and non-hosted sessions:
/// project `-I`, then compiler-owned resource headers, then explicit/default
/// system paths. Hosted Linux relies on the host sysroot for libc/POSIX/Linux
/// headers; rcc's resource directory is not a libc overlay. When
/// `auto_system_include_paths` is enabled, target-default system roots are
/// discovered only when these search paths are requested.
pub fn include_search_paths_for_options(opts: &Options) -> Vec<PathBuf> {
    let mut paths = configured_include_search_paths(opts);
    append_discovered_system_paths(opts, &mut paths);
    paths
}

/// Resolve an include without probing host compiler include roots until the
/// configured `-I`, resource, and `-isystem` search paths have all missed.
pub(crate) fn resolve_header_for_options<F>(
    name: &str,
    system: bool,
    current_dir: &Path,
    opts: &Options,
    exists: F,
) -> Option<PathBuf>
where
    F: FnMut(&Path) -> bool,
{
    resolve_header_for_options_with_origin(name, system, current_dir, opts, exists)
        .map(|resolved| resolved.path)
}

/// Resolve an include and retain the search-list origin of the hit for any
/// nested `#include_next`.
fn resolve_header_for_options_with_origin<F>(
    name: &str,
    system: bool,
    current_dir: &Path,
    opts: &Options,
    mut exists: F,
) -> Option<ResolvedHeader>
where
    F: FnMut(&Path) -> bool,
{
    let as_path = Path::new(name);
    if as_path.is_absolute() {
        return exists(as_path).then(|| ResolvedHeader {
            path: as_path.to_path_buf(), origin: IncludeOrigin::Start,
        });
    }
    let quick_paths = configured_include_search_paths(opts);
    if let Some(found) = resolve_header_with_origin(
        name, system, current_dir, &quick_paths, &mut exists,
    ) {
        return Some(found);
    }
    if !opts.auto_system_include_paths {
        return None;
    }
    let mut full_index = quick_paths.len();
    for dir in discover_system_include_paths(&opts.target, opts.sysroot.as_deref()) {
        if quick_paths.contains(&dir) {
            continue;
        }
        let index = full_index;
        full_index += 1;
        let candidate = dir.join(as_path);
        if exists(&candidate) {
            return Some(ResolvedHeader {
                path: candidate,
                origin: IncludeOrigin::SearchPath { index, root: dir },
            });
        }
    }
    None
}

/// Resolve a GNU `#include_next`-style probe without eagerly probing host
/// compiler include roots when a quick-path hit is found.
pub(crate) fn resolve_header_next_for_options<F>(
    name: &str,
    origin: &IncludeOrigin,
    current_dir: &Path,
    opts: &Options,
    exists: F,
) -> Option<PathBuf>
where
    F: FnMut(&Path) -> bool,
{
    resolve_header_next_for_options_with_origin(name, origin, current_dir, opts, exists)
        .0.map(|resolved| resolved.path)
}

/// Resolve `#include_next` from the active file's recorded search origin and
/// return the search origin of the selected successor header.
fn resolve_header_next_for_options_with_origin<F>(
    name: &str,
    origin: &IncludeOrigin,
    current_dir: &Path,
    opts: &Options,
    mut exists: F,
) -> (Option<ResolvedHeader>, PathBuf)
where
    F: FnMut(&Path) -> bool,
{
    let as_path = Path::new(name);
    if as_path.is_absolute() {
        return (
            exists(as_path).then(|| ResolvedHeader {
                path: as_path.to_path_buf(), origin: IncludeOrigin::Start,
            }),
            current_dir.to_path_buf(),
        );
    }
    let (start_index, skipped_dir, skip_root) = include_next_bound(origin, current_dir);
    let quick_paths = configured_include_search_paths(opts);
    for (index, dir) in quick_paths.iter().enumerate() {
        if index < start_index {
            continue;
        }
        if skip_root.is_some_and(|root| same_directory(dir, root)) {
            continue;
        }
        let candidate = dir.join(as_path);
        if exists(&candidate) {
            return (
                Some(ResolvedHeader {
                    path: candidate,
                    origin: IncludeOrigin::SearchPath { index, root: dir.clone() },
                }),
                skipped_dir,
            );
        }
    }
    if opts.auto_system_include_paths {
        let mut full_index = quick_paths.len();
        for dir in discover_system_include_paths(&opts.target, opts.sysroot.as_deref()) {
            if quick_paths.contains(&dir) {
                continue;
            }
            let index = full_index;
            full_index += 1;
            if index < start_index {
                continue;
            }
            if skip_root.is_some_and(|root| same_directory(&dir, root)) {
                continue;
            }
            let candidate = dir.join(as_path);
            if exists(&candidate) {
                return (
                    Some(ResolvedHeader {
                        path: candidate,
                        origin: IncludeOrigin::SearchPath { index, root: dir },
                    }),
                    skipped_dir,
                );
            }
        }
    }
    (None, skipped_dir)
}

/// Discover target-default system include directories.
///
/// The returned list contains only directories that exist on this host, so
/// production preprocessing does not waste probes on impossible paths. Tests use
/// the private candidate builder below to validate platform-specific path shapes
/// without depending on the executing machine.
pub fn discover_system_include_paths(target: &TargetInfo, sysroot: Option<&Path>) -> Vec<PathBuf> {
    system_include_candidates(target, sysroot).into_iter().filter(|path| path.is_dir()).fold(
        Vec::new(),
        |mut acc, path| {
            if !acc.contains(&path) {
                acc.push(path);
            }
            acc
        },
    )
}

fn system_include_candidates(target: &TargetInfo, sysroot: Option<&Path>) -> Vec<PathBuf> {
    match target.os {
        Os::Linux => linux_system_include_candidates(target, sysroot),
        Os::Darwin => darwin_system_include_candidates(sysroot),
        Os::Windows => windows_system_include_candidates(sysroot),
        Os::None => Vec::new(),
    }
}

fn linux_system_include_candidates(target: &TargetInfo, sysroot: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    // Cross compilation must never consult the host compiler or unqualified
    // host include directories. Require an explicit sysroot or -I/-isystem.
    if sysroot.is_none() && (target.arch != TargetInfo::host().arch || !cfg!(target_os = "linux")) {
        return paths;
    }
    if sysroot.is_none() {
        if let Some(path) = host_compiler_include_dir() {
            paths.push(path);
        }
    }
    paths.push(rooted_unix_path(sysroot, "/usr/local/include"));
    paths.extend(
        linux_multiarch_include_names(target)
            .into_iter()
            .map(|name| rooted_unix_path(sysroot, &format!("/usr/include/{name}"))),
    );
    paths.push(rooted_unix_path(sysroot, "/usr/include"));
    paths
}

fn linux_multiarch_include_names(target: &TargetInfo) -> Vec<String> {
    let mut names = Vec::new();
    if matches!(target.env, Environment::Gnu) {
        let debian_name = match target.arch {
            Arch::X86_64 => Some("x86_64-linux-gnu"),
            Arch::Aarch64 => Some("aarch64-linux-gnu"),
            Arch::I386 => Some("i386-linux-gnu"),
            Arch::RiscV64(_) | Arch::Wasm32 => None,
        };
        if let Some(name) = debian_name {
            names.push(name.to_owned());
        }
    }
    names.push(target.triple.to_string());
    names
}

fn darwin_system_include_candidates(sysroot: Option<&Path>) -> Vec<PathBuf> {
    if let Some(root) = sysroot {
        return vec![root.join("usr").join("include")];
    }
    let mut paths = Vec::new();
    if let Some(sdk) = xcrun_sdk_path() {
        paths.push(sdk.join("usr").join("include"));
    }
    paths.push(PathBuf::from("/usr/local/include"));
    paths.push(PathBuf::from("/usr/include"));
    paths
}

fn windows_system_include_candidates(sysroot: Option<&Path>) -> Vec<PathBuf> {
    if let Some(root) = sysroot {
        return vec![root.join("include"), root.join("usr").join("include")];
    }
    env_include_paths()
        .into_iter()
        .chain([
            PathBuf::from(r"C:\msys64\ucrt64\include"),
            PathBuf::from(r"C:\msys64\mingw64\include"),
            PathBuf::from(r"C:\msys64\clang64\include"),
        ])
        .collect()
}

fn rooted_unix_path(sysroot: Option<&Path>, absolute: &str) -> PathBuf {
    let path = Path::new(absolute);
    match sysroot {
        Some(root) => root.join(path.strip_prefix("/").unwrap_or(path)),
        None => path.to_path_buf(),
    }
}

fn xcrun_sdk_path() -> Option<PathBuf> {
    let output = Command::new("xcrun").arg("--show-sdk-path").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn host_compiler_include_dir() -> Option<PathBuf> {
    let cc = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
    let key = (cc, std::env::var_os("PATH"));
    type HostCompilerKey = (std::ffi::OsString, Option<std::ffi::OsString>);
    type HostCompilerCache = std::collections::HashMap<HostCompilerKey, Option<PathBuf>>;
    static CACHE: std::sync::LazyLock<std::sync::Mutex<HostCompilerCache>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(HostCompilerCache::new()));
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cached) = cache.get(&key) {
        return cached.clone();
    }
    let discovered = query_host_compiler_include_dir(&key.0);
    cache.insert(key, discovered.clone());
    discovered
}

fn query_host_compiler_include_dir(cc: &std::ffi::OsStr) -> Option<PathBuf> {
    let output = Command::new(cc).arg("-print-file-name=include").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = PathBuf::from(path.trim());
    path.is_dir().then_some(path)
}

fn env_include_paths() -> Vec<PathBuf> {
    std::env::var_os("INCLUDE")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default()
}

/// Return `true` if `tokens` (a header's full pp-token stream, as
/// produced by `crate::lexer::tokenize`) contains a `#pragma once`
/// directive anywhere in the file.
///
/// Unlike the `#ifndef` header-guard shape, `#pragma once` carries no
/// "covers the whole file" requirement: a single occurrence at any
/// position marks the file as include-once. The match criterion is a
/// `#` token that starts a logical line, followed immediately by the
/// identifiers `pragma` then `once`; trailing tokens on the same line
/// are permitted and ignored (matching clang/gcc behaviour).
#[derive(Default)]
struct PragmaOnceProbe {
    older: Option<PpToken>,
    previous: Option<PpToken>,
    found: bool,
}

impl PragmaOnceProbe {
    fn push(&mut self, token: &PpToken, src: &str) {
        if let (Some(hash), Some(pragma)) = (&self.older, &self.previous) {
            if matches!(hash.kind, PpTokenKind::Punct(Punct::Hash))
                && hash.at_line_start
                && pragma.kind == PpTokenKind::Ident
                && token.kind == PpTokenKind::Ident
                && slice_text(pragma, src) == "pragma"
                && slice_text(token, src) == "once"
            {
                self.found = true;
            }
        }
        self.older = self.previous.take();
        self.previous = Some(*token);
    }
}

/// Determine whether a tokenized header contains a line-leading
/// `#pragma once`, independent of its position in the file.
/// The historical slice interface now delegates to a constant-window probe.
pub fn detect_pragma_once(tokens: &[PpToken], src: &str) -> bool {
    let mut probe = PragmaOnceProbe::default();
    for token in tokens {
        probe.push(token, src);
    }
    probe.found
}

fn slice_text<'a>(tok: &PpToken, src: &'a str) -> &'a str {
    &src[tok.span.lo.0 as usize..tok.span.hi.0 as usize]
}

/// Strip the surrounding `<...>` or `"..."` delimiters from a raw
/// `Directive::Include::header` value. Returns the inner filename; if no
/// recognisable delimiter pair is present, returns the input unchanged.
///
/// The preprocessor's directive parser stores the header as the raw
/// source substring (`<stdio.h>` or `"util.h"`); [`resolve_header`] wants
/// just `stdio.h` / `util.h`.
pub fn strip_header_delimiters(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'<' && last == b'>') || (first == b'"' && last == b'"') {
            return &raw[1..raw.len() - 1];
        }
    }
    raw
}

impl Preprocessor<'_> {
    /// Resolve, load, and recursively preprocess an `#include` directive.
    ///
    /// `header` is the raw header text from `Directive::Include::header`
    /// (delimiters included); `is_system` selects `<...>` vs `"..."`;
    /// `directive_span` labels the failing `#include` line on an E0021
    /// diagnostic; `current_file` is the file id the directive was
    /// issued from (used to derive the current directory for the
    /// `"..."` search rule).
    ///
    /// The collecting compatibility wrapper below uses the same sink
    /// implementation as the streaming parent include path. On failure,
    /// the callback output is tentative until all diagnostics are checked.
    /// Include-guard caching (04-04) and `#pragma once` caching
    /// (04-05) both short-circuit repeated inclusions here.
    pub fn process_include(
        &mut self,
        header: &str,
        is_system: bool,
        directive_span: Span,
        current_file: FileId,
    ) -> Vec<PpToken> {
        let mut output = Vec::new();
        let mut emitted_tokens = 0usize;
        self.process_include_with_sink(
            header, is_system, directive_span, current_file,
            &mut emitted_tokens, &mut |_, chunk| output.extend(chunk),
        );
        if self.output_limit_reported {
            output.clear();
        }
        output
    }

    pub(crate) fn process_include_with_sink<F>(
        &mut self,
        header: &str,
        is_system: bool,
        directive_span: Span,
        current_file: FileId,
        emitted_tokens: &mut usize,
        sink: &mut F,
    )
    where
        F: FnMut(&Self, Vec<PpToken>),
    {
        let name = strip_header_delimiters(header);

        let current_dir: PathBuf = {
            let sm = self.session.source_map.read().unwrap();
            sm.file(current_file)
                .name
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        };
        let Some(resolved) =
            resolve_header_for_options_with_origin(name, is_system, &current_dir, &self.session.opts,
                |path| path.is_file() || self.session.has_virtual_file(path))
        else {
            self.session.handler.emit(&cannot_find_header(directive_span, name, is_system));
            return;
        };

        self.process_resolved_include_with_sink(
            resolved, is_system, directive_span, current_file, emitted_tokens, sink,
        )
    }

    /// Resolve, load, and recursively preprocess a GNU `#include_next`.
    pub fn process_include_next(
        &mut self,
        header: &str,
        is_system: bool,
        directive_span: Span,
        current_file: FileId,
    ) -> Vec<PpToken> {
        let mut output = Vec::new();
        let mut emitted_tokens = 0usize;
        self.process_include_next_with_sink(
            header, is_system, directive_span, current_file,
            &mut emitted_tokens, &mut |_, chunk| output.extend(chunk),
        );
        if self.output_limit_reported {
            output.clear();
        }
        output
    }

    pub(crate) fn process_include_next_with_sink<F>(
        &mut self,
        header: &str,
        is_system: bool,
        directive_span: Span,
        current_file: FileId,
        emitted_tokens: &mut usize,
        sink: &mut F,
    )
    where
        F: FnMut(&Self, Vec<PpToken>),
    {
        let name = strip_header_delimiters(header);
        let current_dir = {
            let sm = self.session.source_map.read().unwrap();
            sm.file(current_file).name.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        };
        let origin = self.active_include_origin(current_file);
        let (resolved, skipped_dir) = resolve_header_next_for_options_with_origin(
            name,
            &origin,
            &current_dir,
            &self.session.opts,
            |path| path.is_file() || self.session.has_virtual_file(path),
        );
        let Some(resolved) = resolved else {
            self.session.handler.emit(&cannot_find_include_next(
                directive_span,
                name,
                &skipped_dir,
            ));
            return;
        };

        self.process_resolved_include_with_sink(
            resolved, is_system, directive_span, current_file, emitted_tokens, sink,
        )
    }

    /// Rescan a header to fingerprint its canonical include-guard shape.
    /// `#pragma once` is deliberately not probed here: directives inside a
    /// skipped conditional group are inactive, so raw-token detection would
    /// incorrectly make a later inclusion a no-op. The normal directive
    /// dispatcher records active `#pragma once` occurrences.
    fn scan_header_fingerprint_bounded(
        &mut self,
        file: FileId,
        src: &str,
        need_guard: bool,
    ) -> Option<Option<crate::span::Symbol>> {
        if self.halted {
            return None;
        }
        if self.session.source_map.read().unwrap().file(file).is_streaming() {
            // A recursive include of the streamed root may require the same
            // guard fingerprint as a normal file. Reuse the window reader
            // and physical identity, including any retired windows it restores.
            let path = self.session.source_map.read().unwrap().file(file).name.clone();
            let input = match std::fs::File::open(&path) {
                Ok(input) => input,
                Err(error) => {
                    self.session.handler.err(format!("cannot read C source {}: {error}", path.display())).emit();
                    self.halted = true;
                    return None;
                }
            };
            let map = self.session.source_map.clone();
            let mut raw = crate::source_reader::SourceReader::new(std::io::BufReader::new(input), map.clone(), file);
            let remaining = self.input_token_limit.saturating_sub(self.input_tokens_seen);
            let mut seen = 0usize;
            let mut last_span = None;
            let mut probe = crate::guard::GuardProbe::default();
            {
                let tokens = raw.by_ref().take(remaining.saturating_add(1)).inspect(|token| {
                    seen += 1;
                    last_span = Some(token.span);
                });
                for line in crate::line_stream::LineStream::new(tokens) {
                    if need_guard && !line.is_empty() {
                        let (text, base) = crate::line_source_window(&map, &line);
                        probe.push(&line, crate::source_window::SourceWindow::new(&text, base));
                    }
                }
            }
            if let Some(error) = raw.take_error() {
                self.session.handler.err(format!("cannot read C source {}: {error}", path.display())).emit();
                self.halted = true;
                return None;
            }
            if seen > remaining {
                self.report_input_token_limit(last_span.expect("overflow has a token"));
                return None;
            }
            self.input_tokens_seen += seen;
            return Some(if need_guard { probe.finish(&mut self.session.interner) } else { None });
        }
        let remaining = self.input_token_limit.saturating_sub(self.input_tokens_seen);
        let mut seen = 0usize;
        let mut last_span = None;
        let tokens = crate::lexer::tokenize(file, src)
            .take(remaining.saturating_add(1))
            .inspect(|token| {
                seen += 1;
                last_span = Some(token.span);
            });

        let guard = if need_guard {
            detect_guard_iter(tokens, src, &mut self.session.interner)
        } else {
            tokens.for_each(drop);
            None
        };
        if seen > remaining {
            self.report_input_token_limit(last_span.expect("overflow has a token"));
            return None;
        }
        self.input_tokens_seen += seen;
        Some(guard)
    }

    fn process_resolved_include_with_sink<F>(
        &mut self,
        resolved: ResolvedHeader,
        is_system: bool,
        directive_span: Span,
        current_file: FileId,
        emitted_tokens: &mut usize,
        sink: &mut F,
    )
    where
        F: FnMut(&Self, Vec<PpToken>),
    {
        let ResolvedHeader { path: resolved, origin } = resolved;
        self.session.record_source_dependency(resolved.clone(), is_system);

        // Dedupe on the resolved path: if this header was already
        // loaded during a prior `#include`, reuse its existing
        // `FileId` so the include-guard cache (keyed by `FileId`) is
        // stable across repeat inclusions. Only real loaded paths enter
        // this map: `#line` virtual files and synthetic expansion files
        // can share a spelling without owning includable source bytes.
        let existing = self.loaded_headers.get(&resolved).copied();
        let mut new_file = match existing {
            Some(id) => id,
            None => match self.load_include_source_bounded(&resolved, directive_span) {
                Ok(Some(id)) => {
                    self.loaded_headers.insert(resolved.clone(), id);
                    id
                }
                Ok(None) => return,
                Err(err) => {
                    self.session.handler.emit(&cannot_load_header(directive_span, &resolved, &err));
                    return;
                }
            },
        };

        // `#pragma once` fast path: a previous inclusion marked this
        // file as include-once, so any further inclusion is an
        // unconditional no-op. Checked ahead of the `#ifndef` guard
        // fast path because the pragma is cheaper — no macro-table
        // lookup — and semantically non-overridable (there is no
        // `#undef` for it).
        if self.pragma_once.contains_key(&new_file) {
            return;
        }

        // Include-guard fast path: if a previous inclusion of the
        // same file detected a `#ifndef X / #define X / ... / #endif`
        // guard *and* `X` is still defined, the body would expand to
        // nothing. Elide the work entirely — O(1) skip.
        if let Some(&guard_sym) = self.include_guards.get(&new_file) {
            if self.macros.is_defined(guard_sym) {
                return;
            }
        }

        // A completed streamed header may be unguarded, or re-entered
        // after its guard is undefined. Use a fresh physical identity: surviving
        // definitions and location metadata keep referencing the old sparse
        // snapshot, regardless of whether the disk file has changed.
        let compacted = self.session.source_map.read().unwrap().file(new_file).is_compacted();
        if compacted {
            new_file = match self.load_include_source_bounded(&resolved, directive_span) {
                Ok(Some(id)) => id,
                Ok(None) => return,
                Err(err) => {
                    self.session.handler.emit(&cannot_load_header(directive_span, &resolved, &err));
                    return;
                }
            };
            self.loaded_headers.insert(resolved.clone(), new_file);
        }

        if self.active_includes.contains_key(&new_file) && self.include_depth_budget_exhausted {
            // Recovery after the include-depth diagnostic must stay linear;
            // re-processing a branching recursive header under fresh state
            // would retry exhausted subtrees exponentially.
            return;
        }
        let include_state = self.current_include_state();
        if self.active_includes.contains_key(&new_file)
            && self.include_state_already_active(new_file, include_state)
        {
            // Ad-hoc guard detection on cycle entry: a header may
            // be guarded with `#ifndef X / #define X / ... / #endif`
            // but the guard cache is populated only after the first
            // inclusion completes. Cross-file mutual inclusion (e.g.
            // curl.h → multi.h → curl.h) hits this path before the
            // guard cache is set. If the file does have a guard and
            // the guard symbol is already defined, the second
            // inclusion would expand to nothing — silent skip.
            if !self.include_guards.contains_key(&new_file)
                && !self.guard_scanned.contains_key(&new_file) {
                let src = self.session.source_map.read().unwrap().file(new_file).src.clone();
                let Some(guard) = self.scan_header_fingerprint_bounded(
                    new_file, &src, true,
                ) else {
                    return;
                };
                self.guard_scanned.insert(new_file, ());
                if let Some(guard) = guard {
                    self.include_guards.insert(new_file, guard);
                }
            }
            if let Some(&guard_sym) = self.include_guards.get(&new_file) {
                if self.macros.is_defined(guard_sym) {
                    return;
                }
            }
            let edge = (current_file, new_file);
            if !self.diagnosed_include_cycles.contains_key(&edge) {
                self.session.handler.emit(&recursive_include_cycle(directive_span, &resolved));
                self.diagnosed_include_cycles.insert(edge, ());
            }
            return;
        }

        if self.include_depth >= MAX_INCLUDE_DEPTH {
            self.include_depth_budget_exhausted = true;
            self.session.handler.emit(&include_depth_exceeded(
                directive_span,
                &resolved,
                MAX_INCLUDE_DEPTH,
            ));
            return;
        }

        *self.active_includes.entry(new_file).or_insert(0) += 1;
        self.push_active_include_state(new_file, include_state);
        self.include_depth += 1;
        self.run_with_sink_budget_from(new_file, origin, emitted_tokens, sink);
        self.include_depth -= 1;
        self.pop_active_include_state(new_file);
        if let Some(count) = self.active_includes.get_mut(&new_file) {
            *count -= 1;
            if *count == 0 {
                self.active_includes.remove(&new_file);
            }
        }

        // First-inclusion fingerprinting: scan for both the
        // `#pragma once` marker and the canonical `#ifndef` guard
        // shape. The two are deliberately independent — headers in
        // the wild commonly use `#pragma once` *and* a traditional
        // `#ifndef` guard for portability — and either, alone, is
        // sufficient to short-circuit the next inclusion. The source
        // buffer is cloned once and reused by both detectors.
        //
        // Detection runs against a *raw* re-tokenisation of the file,
        // not against `tokens`: since task 04-08 macro-expands and
        // consumes directive lines inside `run`, the returned stream
        // no longer contains `#pragma` / `#ifndef` punctuator shapes.
        // The detectors inspect directive shape, so they must see the
        // pre-expansion token stream.
        let need_guard_scan = !self.halted && !self.cancelled.get()
            && !self.include_guards.contains_key(&new_file)
            && !self.guard_scanned.contains_key(&new_file);
        if need_guard_scan {
            let src = self.session.source_map.read().unwrap().file(new_file).src.clone();
            // Fingerprinting runs AFTER run(new_file) and must inspect
            // the raw source rather than macro-expanded tokens. The
            // incremental scanner charges the exact lexical work but
            // retains only one logical line.
            let Some(guard) = self.scan_header_fingerprint_bounded(
                new_file, &src, need_guard_scan,
            ) else {
                return;
            };
            if need_guard_scan {
                if let Some(guard) = guard {
                    self.include_guards.insert(new_file, guard);
                    // Guard recognition is only a cache hint; the real
                    // directive already defined (or did not define) it.
                }
            }
        }

        // No scanner, conditional frame or expansion cursor of this header
        // remains active after the recursive sink has returned.
        self.reclaim_completed_header(new_file);
    }
}

fn cannot_find_header(span: Span, name: &str, is_system: bool) -> Diagnostic {
    let form = if is_system { "<...>" } else { "\"...\"" };
    Diagnostic {
        level: Level::Error,
        code: Some(E0021),
        message: format!("cannot find header `{name}`"),
        labels: vec![Label {
            span,
            message: format!("{form} header not found in any search path"),
            primary: true,
        }],
        notes: vec!["C99 §6.10.2: `\"...\"` searches the current file's directory first, \
             then command-line, compiler-resource, and system include paths; `<...>` skips the \
             current file directory"
            .into()],
        help: vec![
            "add the containing directory to the include path (e.g. `-I` or `-isystem`)".into()
        ],
    }
}

fn cannot_find_include_next(span: Span, name: &str, skipped_dir: &Path) -> Diagnostic {
    Diagnostic {
        level: Level::Error,
        code: Some(E0021),
        message: format!("cannot find next header `{name}`"),
        labels: vec![Label {
            span,
            message: "GNU `#include_next` did not find a later matching header".into(),
            primary: true,
        }],
        notes: vec![format!(
            "`#include_next` starts after the include search directory `{}`",
            skipped_dir.display()
        )],
        help: vec![
            "add a later include directory containing the requested header or use ordinary \
             `#include` if the current directory should be searched"
                .into(),
        ],
    }
}

fn cannot_load_header(span: Span, path: &Path, err: &std::io::Error) -> Diagnostic {
    Diagnostic {
        level: Level::Error,
        code: Some(E0021),
        message: format!("failed to read header `{}`", path.display()),
        labels: vec![Label {
            span,
            message: format!("I/O error while loading include target: {err}"),
            primary: true,
        }],
        notes: vec![],
        help: vec![],
    }
}

fn include_depth_exceeded(span: Span, path: &Path, limit: usize) -> Diagnostic {
    Diagnostic {
        level: Level::Error,
        code: Some(E0021),
        message: format!("include nesting exceeds {limit} while loading `{}`", path.display()),
        labels: vec![Label {
            span,
            message: "this include would exceed the maximum include nesting depth".into(),
            primary: true,
        }],
        notes: vec![
            "finite conditional self-inclusion is allowed, but unbounded include cycles must be \
             stopped before they overflow the compiler stack"
                .into(),
        ],
        help: vec!["break the include cycle or add a guard around the recursive include".into()],
    }
}

fn recursive_include_cycle(span: Span, path: &Path) -> Diagnostic {
    Diagnostic {
        level: Level::Error,
        code: Some(E0021),
        message: format!("recursive include cycle while loading `{}`", path.display()),
        labels: vec![Label {
            span,
            message: "this include target is already active in the include stack".into(),
            primary: true,
        }],
        notes: vec![
            "the preprocessor skipped this recursive edge so malformed include graphs do not \
             grow exponentially"
                .into(),
        ],
        help: vec!["add an include guard or `#pragma once` to the recursive header".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    use crate::diagnostics::{CaptureEmitter, Handler};
    use crate::session::{Options, Session, TargetInfo, TargetTriple};
    use crate::span::BytePos;
    use tempfile::TempDir;

    fn write_file(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).expect("write test header");
        path
    }

    // ── resolve_header ──────────────────────────────────────────────

    #[test]
    fn cross_linux_headers_require_explicit_roots() {
        let triple = if TargetInfo::host().arch == Arch::X86_64 {
            "aarch64-unknown-linux-gnu"
        } else {
            "x86_64-unknown-linux-gnu"
        };
        let target = TargetInfo::from_triple(&TargetTriple::new(triple)).unwrap();
        assert!(linux_system_include_candidates(&target, None).is_empty());
        let root = Path::new("/cross-sdk");
        let paths = linux_system_include_candidates(&target, Some(root));
        assert!(!paths.is_empty());
        assert!(paths.iter().all(|path| path.starts_with(root)));
    }

    #[test]
    fn local_form_finds_header_next_to_current_file() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "util.h", "int util;\n");
        let hit = resolve_header("util.h", false, tmp.path(), &[]);
        assert_eq!(hit.as_deref(), Some(tmp.path().join("util.h").as_path()));
    }

    #[test]
    fn local_form_falls_back_to_include_paths() {
        let src_dir = TempDir::new().unwrap();
        let inc_dir = TempDir::new().unwrap();
        write_file(inc_dir.path(), "lib.h", "int lib;\n");
        let hit = resolve_header("lib.h", false, src_dir.path(), &[inc_dir.path().to_path_buf()]);
        assert_eq!(hit.as_deref(), Some(inc_dir.path().join("lib.h").as_path()));
    }

    #[test]
    fn local_form_prefers_current_dir_over_include_paths() {
        // Two files named `shared.h` — in the current directory and on an
        // include path. §6.10.2 requires the current-dir copy to win for
        // the `"..."` form.
        let src_dir = TempDir::new().unwrap();
        let inc_dir = TempDir::new().unwrap();
        let local = write_file(src_dir.path(), "shared.h", "int local;\n");
        write_file(inc_dir.path(), "shared.h", "int remote;\n");
        let hit =
            resolve_header("shared.h", false, src_dir.path(), &[inc_dir.path().to_path_buf()]);
        assert_eq!(hit.as_deref(), Some(local.as_path()));
    }

    #[test]
    fn system_form_ignores_current_dir() {
        // `<...>` must skip the current-dir lookup even if a matching
        // file sits right there.
        let src_dir = TempDir::new().unwrap();
        let inc_dir = TempDir::new().unwrap();
        write_file(src_dir.path(), "sys.h", "int wrong;\n");
        let expected = write_file(inc_dir.path(), "sys.h", "int right;\n");
        let hit = resolve_header("sys.h", true, src_dir.path(), &[inc_dir.path().to_path_buf()]);
        assert_eq!(hit.as_deref(), Some(expected.as_path()));
    }

    #[test]
    fn system_form_without_matching_path_returns_none() {
        let tmp = TempDir::new().unwrap();
        assert!(resolve_header("stddef.h", true, tmp.path(), &[]).is_none());
    }

    #[test]
    fn include_paths_searched_in_order() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        // Both paths contain `pick.h`; the first one listed must win.
        let expected = write_file(first.path(), "pick.h", "int first;\n");
        write_file(second.path(), "pick.h", "int second;\n");
        let cwd = TempDir::new().unwrap();
        let hit = resolve_header(
            "pick.h",
            true,
            cwd.path(),
            &[first.path().to_path_buf(), second.path().to_path_buf()],
        );
        assert_eq!(hit.as_deref(), Some(expected.as_path()));
    }

    #[test]
    fn include_search_paths_place_user_before_builtin_before_system_paths() {
        let user = PathBuf::from("__rcc_user_include__");
        let system = PathBuf::from("__rcc_system_include__");
        let paths =
            include_search_paths(std::slice::from_ref(&user), std::slice::from_ref(&system));

        let user_pos = paths.iter().position(|path| path == &user).expect("user include path");
        let builtin_pos = paths
            .iter()
            .position(|path| path == &builtin_include_dir())
            .expect("builtin include path");
        let system_pos =
            paths.iter().position(|path| path == &system).expect("system include path");
        assert!(user_pos < builtin_pos, "-I paths must precede compiler resource headers");
        assert!(
            builtin_pos < system_pos,
            "compiler resource headers must precede -isystem/default system paths"
        );
    }

    #[test]
    fn hosted_linux_include_search_keeps_compiler_resource_before_system_paths() {
        let user = PathBuf::from("__rcc_user_include__");
        let system = PathBuf::from("__rcc_system_include__");
        let opts = Options {
            include_paths: vec![user.clone()],
            system_include_paths: vec![system.clone()],
            linux_gnu_hosted: true,
            ..Options::default()
        };
        let paths = include_search_paths_for_options(&opts);

        let user_pos = paths.iter().position(|path| path == &user).expect("user include path");
        let system_pos =
            paths.iter().position(|path| path == &system).expect("system include path");
        let builtin_pos = paths
            .iter()
            .position(|path| path == &builtin_include_dir())
            .expect("builtin include path");
        assert!(user_pos < builtin_pos, "-I paths must still precede compiler headers");
        assert!(
            builtin_pos < system_pos,
            "compiler-owned headers must precede host system paths even in hosted mode"
        );
    }

    #[test]
    fn project_i_header_precedes_compiler_resource_for_system_form() {
        let src_dir = TempDir::new().unwrap();
        let inc_dir = TempDir::new().unwrap();
        write_file(inc_dir.path(), "stddef.h", "int user_stddef_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session(src_dir.path(), vec![inc_dir.path().to_path_buf()]);
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("<stddef.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("user_stddef_marker"), "project -I header must win: {text}");
        assert!(!text.contains("size_t"), "resource stddef.h must not steal project -I: {text}");
        assert!(cap.diagnostics().is_empty(), "project system include must not diagnose");
        let deps = sess.source_dependencies();
        assert!(
            deps.iter().any(|dep| dep.path == inc_dir.path().join("stddef.h")),
            "dependency trace must record the exact selected -I header: {deps:?}"
        );
    }

    #[test]
    fn quoted_current_dir_precedes_project_i_and_resource_headers() {
        let src_dir = TempDir::new().unwrap();
        let inc_dir = TempDir::new().unwrap();
        write_file(src_dir.path(), "stddef.h", "int local_stddef_marker;\n");
        write_file(inc_dir.path(), "stddef.h", "int user_stddef_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session(src_dir.path(), vec![inc_dir.path().to_path_buf()]);
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("\"stddef.h\"", false, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("local_stddef_marker"), "quoted local header must win: {text}");
        assert!(!text.contains("user_stddef_marker"), "{text}");
        assert!(!text.contains("size_t"), "{text}");
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn compiler_resource_header_precedes_host_system_header() {
        let src_dir = TempDir::new().unwrap();
        let sys_dir = TempDir::new().unwrap();
        write_file(sys_dir.path(), "stddef.h", "int host_stddef_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session_with_system_paths(src_dir.path(), Vec::new(), vec![sys_dir.path().into()]);
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("<stddef.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("size_t"), "resource stddef.h must define size_t: {text}");
        assert!(
            !text.contains("host_stddef_marker"),
            "compiler-owned stddef.h must shadow host system header: {text}"
        );
        assert!(cap.diagnostics().is_empty(), "resource system include must not diagnose");
        let deps = sess.source_dependencies();
        assert!(
            deps.iter().any(|dep| dep.path == builtin_include_dir().join("stddef.h")),
            "dependency trace must record exact resource header: {deps:?}"
        );
    }

    #[test]
    fn hosted_linux_finds_host_system_header_when_resource_root_does_not_own_it() {
        let src_dir = TempDir::new().unwrap();
        let sys_dir = TempDir::new().unwrap();
        let header = write_file(sys_dir.path(), "stdio.h", "int host_stdio_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session_with_system_paths(src_dir.path(), Vec::new(), vec![sys_dir.path().into()]);
        sess.opts.linux_gnu_hosted = true;
        let span = dummy_span(main_id);

        let tokens = Preprocessor::new(&mut sess).process_include("<stdio.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("host_stdio_marker"), "host system header must be found: {text}");
        assert!(cap.diagnostics().is_empty(), "hosted system include must not diagnose");
        assert!(
            sess.source_dependencies().iter().any(|dep| dep.path == header && dep.system),
            "dependency trace must record exact host system header"
        );
    }

    #[test]
    fn host_system_header_remains_discoverable_after_resource_layer() {
        let src_dir = TempDir::new().unwrap();
        let sys_dir = TempDir::new().unwrap();
        let header_path = write_file(sys_dir.path(), "host-only.h", "int host_only_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session_with_system_paths(src_dir.path(), Vec::new(), vec![sys_dir.path().into()]);
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("<host-only.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("host_only_marker"), "host-only system header must be found: {text}");
        assert!(cap.diagnostics().is_empty());
        assert!(
            sess.source_dependencies().iter().any(|dep| dep.path == header_path && dep.system),
            "dependency trace must record exact host system header"
        );
    }

    #[test]
    fn include_next_skips_current_include_dir() {
        let src_dir = TempDir::new().unwrap();
        let first_dir = TempDir::new().unwrap();
        let second_dir = TempDir::new().unwrap();
        write_file(first_dir.path(), "string.h", "#include_next <string.h>\nint from_first_dir;\n");
        write_file(second_dir.path(), "string.h", "int from_second_dir;\n");
        let (mut sess, main_id, cap) = seed_session(
            src_dir.path(),
            vec![first_dir.path().to_path_buf(), second_dir.path().to_path_buf()],
        );
        let span = dummy_span(main_id);

        let tokens =
            Preprocessor::new(&mut sess).process_include("<string.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("from_first_dir"), "wrapper header body should remain: {text}");
        assert!(
            text.contains("from_second_dir"),
            "include_next should resolve the later matching header: {text}"
        );
        assert_eq!(
            text.matches("from_first_dir").count(),
            1,
            "include_next must not recurse into the wrapper header: {text}"
        );
        assert!(cap.diagnostics().is_empty(), "include_next fixture should not diagnose");
    }

    #[test]
    fn include_next_skips_include_root_for_subdirectory_header() {
        let src_dir = TempDir::new().unwrap();
        let first_dir = TempDir::new().unwrap();
        let second_dir = TempDir::new().unwrap();
        fs::create_dir_all(first_dir.path().join("sys")).unwrap();
        fs::create_dir_all(second_dir.path().join("sys")).unwrap();
        write_file(
            &first_dir.path().join("sys"),
            "stat.h",
            "#include_next <sys/stat.h>\nint from_first_sys_stat;\n",
        );
        write_file(&second_dir.path().join("sys"), "stat.h", "int from_second_sys_stat;\n");
        let (mut sess, main_id, cap) = seed_session(
            src_dir.path(),
            vec![first_dir.path().to_path_buf(), second_dir.path().to_path_buf()],
        );
        let span = dummy_span(main_id);

        let tokens =
            Preprocessor::new(&mut sess).process_include("<sys/stat.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("from_first_sys_stat"), "{text}");
        assert!(
            text.contains("from_second_sys_stat"),
            "include_next should skip the include root, not the physical sys/ dir: {text}"
        );
        assert_eq!(
            text.matches("from_first_sys_stat").count(),
            1,
            "subdirectory include_next must not recurse into the wrapper header: {text}"
        );
        assert!(cap.diagnostics().is_empty(), "subdirectory include_next should not diagnose");
    }

    #[test]
    fn include_next_uses_subdirectory_search_origin_for_different_header() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(
            &a.join("sub"),
            "wrapper.h",
            "#ifndef WRAPPER_H\n#define WRAPPER_H\n#include_next <target.h>\nint from_wrapper;\n#endif\n",
        );
        write_file(
            &a,
            "target.h",
            "#ifndef TARGET_H\n#define TARGET_H\nint wrong_root;\n#endif\n",
        );
        write_file(
            &b,
            "target.h",
            "#ifndef TARGET_H\n#define TARGET_H\nint correct_next_root;\n#endif\n",
        );
        let root = write_file(
            tmp.path(),
            "main.c",
            "#include <sub/wrapper.h>\n#include <sub/wrapper.h>\n",
        );
        let (text, diags) = run_path_with_include_paths(&root, vec![a.clone(), b.clone()]);
        assert!(text.contains("correct_next_root"), "{text}");
        assert!(text.contains("from_wrapper"), "{text}");
        assert!(!text.contains("wrong_root"), "must skip matching -I root: {text}");
        assert_eq!(text.matches("from_wrapper").count(), 1, "wrapper guard: {text}");
        assert_eq!(text.matches("correct_next_root").count(), 1, "target guard: {text}");
        assert!(diags.is_empty(), "{diags:?}");

        let ordinary = write_file(tmp.path(), "ordinary.c", "#include <target.h>\n");
        let (text, diags) = run_path_with_include_paths(&ordinary, vec![a, b]);
        assert!(text.contains("wrong_root"), "ordinary include order: {text}");
        assert!(!text.contains("correct_next_root"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn include_next_tracks_chained_origins_through_nested_subdirectories() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        fs::create_dir_all(a.join("sub").join("deep")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::create_dir_all(&c).unwrap();
        write_file(
            &a.join("sub").join("deep"),
            "wrapper.h",
            "#include_next <mid.h>\nint from_wrapper;\n",
        );
        write_file(&a, "mid.h", "int wrong_a_mid;\n");
        write_file(&b, "mid.h", "#include_next <target.h>\nint from_mid;\n");
        write_file(&b, "target.h", "int wrong_b_target;\n");
        write_file(&c, "target.h", "int correct_c_target;\n");
        let root = write_file(tmp.path(), "main.c", "#include <sub/deep/wrapper.h>\n");
        let (text, diags) =
            run_path_with_include_paths(&root, vec![a, b, c]);
        assert!(text.contains("from_wrapper"), "{text}");
        assert!(text.contains("from_mid"), "{text}");
        assert!(text.contains("correct_c_target"), "{text}");
        assert!(!text.contains("wrong_a_mid"), "{text}");
        assert!(!text.contains("wrong_b_target"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn include_next_from_quoted_current_dir_wrapper_starts_at_search_beginning() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(
            &src.join("sub"),
            "wrapper.h",
            "#include_next \"target.h\"\nint from_current_wrapper;\n",
        );
        write_file(&src.join("sub"), "target.h", "int local_sub_target;\n");
        write_file(&a, "target.h", "int first_root_target;\n");
        write_file(&b, "target.h", "int second_root_target;\n");
        let root = write_file(&src, "main.c", "#include \"sub/wrapper.h\"\n");
        let (text, diags) =
            run_path_with_include_paths(&root, vec![a.clone(), b.clone()]);
        assert!(text.contains("from_current_wrapper"), "{text}");
        assert!(text.contains("first_root_target"), "{text}");
        assert!(!text.contains("local_sub_target"), "{text}");
        assert!(!text.contains("second_root_target"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");

        // Quoted include that falls through to -I a records a's search index.
        let src2 = tmp.path().join("src2");
        fs::create_dir_all(&src2).unwrap();
        write_file(
            &a.join("sub"),
            "target.h",
            "int local_a_sub_target;\n",
        );
        write_file(
            &a.join("sub"),
            "quoted_wrapper.h",
            "#include_next \"target.h\"\nint from_search_quoted;\n",
        );
        let root2 = write_file(&src2, "main.c", "#include \"sub/quoted_wrapper.h\"\n");
        let (text, diags) = run_path_with_include_paths(&root2, vec![a, b]);
        assert!(text.contains("from_search_quoted"), "{text}");
        assert!(text.contains("second_root_target"), "{text}");
        assert!(!text.contains("first_root_target"), "{text}");
        assert!(!text.contains("local_a_sub_target"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn include_next_skips_duplicate_search_roots_like_gcc() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(
            &a.join("sub"),
            "wrapper.h",
            "#include_next <target.h>\nint from_dup_wrapper;\n",
        );
        write_file(&a, "target.h", "int wrong_dup_target;\n");
        write_file(&b, "target.h", "int correct_dup_target;\n");
        let root = write_file(tmp.path(), "main.c", "#include <sub/wrapper.h>\n");
        let (text, diags) =
            run_path_with_include_paths(&root, vec![a.clone(), a.clone(), b]);
        assert!(text.contains("correct_dup_target"), "{text}");
        assert!(!text.contains("wrong_dup_target"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");

        let (text, diags) = run_path_with_include_paths(&root, vec![a.clone(), a]);
        assert!(text.contains("from_dup_wrapper"), "{text}");
        assert!(!text.contains("wrong_dup_target"), "{text}");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("target.h"), "{:?}", diags[0]);
    }

    #[test]
    fn include_next_keeps_user_and_isystem_search_order() {
        let src = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        let sys_first = TempDir::new().unwrap();
        let sys_second = TempDir::new().unwrap();
        fs::create_dir_all(sys_first.path().join("sub")).unwrap();
        write_file(
            &sys_first.path().join("sub"),
            "wrapper.h",
            "#include_next <target.h>\nint from_isystem_wrapper;\n",
        );
        write_file(user.path(), "target.h", "int wrong_user_target;\n");
        write_file(sys_first.path(), "target.h", "int wrong_first_system_target;\n");
        write_file(sys_second.path(), "target.h", "int correct_second_system_target;\n");
        let (mut sess, main_id, cap) = seed_session_with_system_paths(
            src.path(),
            vec![user.path().to_path_buf()],
            vec![sys_first.path().to_path_buf(), sys_second.path().to_path_buf()],
        );
        let span = dummy_span(main_id);
        let tokens = Preprocessor::new(&mut sess)
            .process_include("<sub/wrapper.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);
        assert!(text.contains("from_isystem_wrapper"), "{text}");
        assert!(text.contains("correct_second_system_target"), "{text}");
        assert!(!text.contains("wrong_user_target"), "{text}");
        assert!(!text.contains("wrong_first_system_target"), "{text}");
        assert!(cap.diagnostics().is_empty(), "{:?}", cap.diagnostics());
    }

    #[test]
    fn include_next_absolute_and_primary_sources_start_at_search_beginning() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(
            &a.join("sub"),
            "wrapper.h",
            "#include_next <target.h>\nint from_abs_wrapper;\n",
        );
        write_file(&a, "target.h", "int first_abs_target;\n");
        write_file(&b, "target.h", "int second_abs_target;\n");
        let root = write_file(
            &src,
            "main.c",
            &format!("#include \"{}\"\n", a.join("sub").join("wrapper.h").display()),
        );
        let (text, diags) =
            run_path_with_include_paths(&root, vec![a.clone(), b.clone()]);
        assert!(text.contains("first_abs_target"), "{text}");
        assert!(!text.contains("second_abs_target"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");

        let cliff = write_file(&src, "rootnext.c", "#include_next <target.h>\n");
        let (text, diags) = run_path_with_include_paths(&cliff, vec![a, b]);
        assert!(text.contains("first_abs_target"), "{text}");
        assert!(!text.contains("second_abs_target"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn has_include_next_uses_subdirectory_search_origin() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(
            &a.join("sub"),
            "wrapper.h",
            concat!(
                "#if __has_include_next(<target.h>)\n",
                "probe_target_yes\n",
                "#else\n",
                "probe_target_no\n",
                "#endif\n",
                "#if __has_include_next(<only_a.h>)\n",
                "probe_onlya_yes\n",
                "#else\n",
                "probe_onlya_no\n",
                "#endif\n",
                "int from_probe_wrapper;\n",
            ),
        );
        write_file(&a, "target.h", "int wrong_a_target;\n");
        write_file(&b, "target.h", "int correct_b_target;\n");
        write_file(&a, "only_a.h", "int only_a;\n");
        let root = write_file(tmp.path(), "main.c", "#include <sub/wrapper.h>\n");
        let (text, diags) = run_path_with_include_paths(&root, vec![a, b]);
        assert!(text.contains("probe_target_yes"), "{text}");
        assert!(text.contains("probe_onlya_no"), "{text}");
        assert!(!text.contains("probe_target_no"), "{text}");
        assert!(!text.contains("probe_onlya_yes"), "{text}");
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn include_next_subdir_origin_works_for_streamed_root() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(a.join("sub")).unwrap();
        fs::create_dir_all(&b).unwrap();
        write_file(
            &a.join("sub"),
            "wrapper.h",
            "#include_next <target.h>\nint from_streamed_wrapper;\n",
        );
        write_file(&a, "target.h", "int wrong_stream_target;\n");
        write_file(&b, "target.h", "int correct_stream_target;\n");
        let root = write_file(&src, "main.c", "#include <sub/wrapper.h>\n");
        let (mut sess, cap) = Session::for_test();
        sess.opts.include_paths = vec![a, b];
        let root_id = sess.source_map.write().unwrap().add_stream_file(root);
        let mut pp = Preprocessor::new(&mut sess);
        let mut text = String::new();
        pp.run_with_context_sink(root_id, &mut |context, chunk| {
            let map = context.session.source_map.read().unwrap();
            for token in chunk {
                let lo = token.span.lo.0 as usize;
                let hi = token.span.hi.0 as usize;
                let (source, start, end) = map.file(token.span.file)
                    .source_origin(lo..hi).expect("live token source");
                text.push_str(&source[start..end]);
                text.push(' ');
            }
        });
        assert!(text.contains("from_streamed_wrapper"), "{text}");
        assert!(text.contains("correct_stream_target"), "{text}");
        assert!(!text.contains("wrong_stream_target"), "{text}");
        assert!(cap.diagnostics().is_empty(), "{:?}", cap.diagnostics());
    }

    #[test]
    fn ordinary_include_keeps_first_include_dir() {
        let src_dir = TempDir::new().unwrap();
        let first_dir = TempDir::new().unwrap();
        let second_dir = TempDir::new().unwrap();
        write_file(first_dir.path(), "string.h", "int from_first_dir;\n");
        write_file(second_dir.path(), "string.h", "int from_second_dir;\n");
        let (mut sess, main_id, cap) = seed_session(
            src_dir.path(),
            vec![first_dir.path().to_path_buf(), second_dir.path().to_path_buf()],
        );
        let span = dummy_span(main_id);

        let tokens =
            Preprocessor::new(&mut sess).process_include("<string.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("from_first_dir"), "ordinary include should use first hit: {text}");
        assert!(
            !text.contains("from_second_dir"),
            "ordinary include must not skip ahead like include_next: {text}"
        );
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn missing_include_next_reports_skipped_directory() {
        let src_dir = TempDir::new().unwrap();
        let first_dir = TempDir::new().unwrap();
        write_file(first_dir.path(), "string.h", "#include_next <missing.h>\nint after;\n");
        let (mut sess, main_id, cap) =
            seed_session(src_dir.path(), vec![first_dir.path().to_path_buf()]);
        let span = dummy_span(main_id);

        let tokens =
            Preprocessor::new(&mut sess).process_include("<string.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("after"), "preprocessing should recover after missing include_next");
        let diags = cap.diagnostics();
        assert_eq!(diags.len(), 1, "expected one include_next diagnostic: {diags:?}");
        let diag = &diags[0];
        assert_eq!(diag.code, Some(E0021));
        assert!(diag.message.contains("missing.h"), "{diag:?}");
        assert!(
            diag.notes.iter().any(|note| note.contains("include_next")
                && note.contains(&first_dir.path().display().to_string())),
            "diagnostic should name the skipped directory: {diag:?}"
        );
    }

    #[test]
    fn linux_sysroot_candidates_are_prefixed_in_documented_order() {
        let target = TargetInfo::from_triple(&TargetTriple::new("x86_64-unknown-linux-gnu"))
            .expect("supported linux target");
        let root = PathBuf::from("/custom/root");
        let paths = system_include_candidates(&target, Some(&root));

        assert_eq!(
            paths,
            vec![
                root.join("usr").join("local").join("include"),
                root.join("usr").join("include").join("x86_64-linux-gnu"),
                root.join("usr").join("include").join("x86_64-unknown-linux-gnu"),
                root.join("usr").join("include"),
            ]
        );
    }

    #[test]
    fn linux_multiarch_candidates_include_debian_gnu_name_before_raw_triple() {
        let target = TargetInfo::from_triple(&TargetTriple::new("aarch64-unknown-linux-gnu"))
            .expect("supported linux target");
        let root = PathBuf::from("/custom/root");
        let paths = system_include_candidates(&target, Some(&root));

        let debian = root.join("usr").join("include").join("aarch64-linux-gnu");
        let raw = root.join("usr").join("include").join("aarch64-unknown-linux-gnu");
        let debian_pos = paths.iter().position(|path| path == &debian).expect("debian path");
        let raw_pos = paths.iter().position(|path| path == &raw).expect("raw triple path");
        assert!(debian_pos < raw_pos, "Debian multiarch path must precede raw LLVM triple path");
    }

    #[test]
    fn discover_system_include_paths_filters_missing_candidates() {
        let tmp = TempDir::new().unwrap();
        let usr_include = tmp.path().join("usr").join("include");
        fs::create_dir_all(&usr_include).unwrap();
        let target = TargetInfo::from_triple(&TargetTriple::new("x86_64-unknown-linux-gnu"))
            .expect("supported linux target");

        let paths = discover_system_include_paths(&target, Some(tmp.path()));

        assert_eq!(paths, vec![usr_include]);
    }

    #[test]
    fn absolute_path_bypasses_search() {
        let tmp = TempDir::new().unwrap();
        let abs = write_file(tmp.path(), "abs.h", "int abs;\n");
        let abs_str = abs.to_string_lossy().into_owned();
        // Unrelated directories as the "current dir" / include paths
        // prove they are never consulted for absolute names.
        let other = TempDir::new().unwrap();
        let hit = resolve_header(&abs_str, false, other.path(), &[]);
        assert_eq!(hit.as_deref(), Some(abs.as_path()));
    }

    #[test]
    fn missing_file_returns_none() {
        let tmp = TempDir::new().unwrap();
        assert!(resolve_header("nope.h", false, tmp.path(), &[]).is_none());
        assert!(resolve_header("nope.h", true, tmp.path(), &[tmp.path().to_path_buf()]).is_none());
    }

    // ── strip_header_delimiters ─────────────────────────────────────

    #[test]
    fn strip_removes_angle_brackets() {
        assert_eq!(strip_header_delimiters("<stdio.h>"), "stdio.h");
    }

    #[test]
    fn strip_removes_double_quotes() {
        assert_eq!(strip_header_delimiters("\"util.h\""), "util.h");
    }

    #[test]
    fn strip_leaves_bare_name_alone() {
        assert_eq!(strip_header_delimiters("bare.h"), "bare.h");
        assert_eq!(strip_header_delimiters(""), "");
        assert_eq!(strip_header_delimiters("<unclosed"), "<unclosed");
    }

    // ── process_include end-to-end ──────────────────────────────────

    /// Build a session with a capture emitter, seed it with `main.c` in
    /// `dir`, return `(session, main_file_id, capture)`. The `main.c`
    /// itself is empty — tests only care about include resolution from
    /// its location.
    fn seed_session(dir: &Path, include_paths: Vec<PathBuf>) -> (Session, FileId, CaptureEmitter) {
        seed_session_with_system_paths(dir, include_paths, Vec::new())
    }

    fn seed_session_with_system_paths(
        dir: &Path,
        include_paths: Vec<PathBuf>,
        system_include_paths: Vec<PathBuf>,
    ) -> (Session, FileId, CaptureEmitter) {
        let main_path = write_file(dir, "main.c", "");
        let cap = CaptureEmitter::new();
        let opts = Options { include_paths, system_include_paths, ..Options::default() };
        let sess = Session::with_handler(opts, Handler::with_emitter(Box::new(cap.clone())));
        let main_id = sess.source_map.write().unwrap().load_file(&main_path).expect("load main.c");
        (sess, main_id, cap)
    }

    fn dummy_span(file: FileId) -> Span {
        Span::new(file, BytePos(0), BytePos(0))
    }

    fn joined_token_text(sess: &Session, tokens: &[PpToken]) -> String {
        tokens
            .iter()
            .map(|tok| {
                let sm = sess.source_map.read().unwrap();
                let file = sm.file(tok.span.file);
                file.src[tok.span.lo.0 as usize..tok.span.hi.0 as usize].to_string()
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn run_path_with_include_paths(
        path: &Path,
        include_paths: Vec<PathBuf>,
    ) -> (String, Vec<crate::diagnostics::Diagnostic>) {
        let cap = CaptureEmitter::new();
        let opts = Options { include_paths, auto_system_include_paths: false, ..Options::default() };
        let mut sess =
            Session::with_handler(opts, Handler::with_emitter(Box::new(cap.clone())));
        let root = sess.source_map.write().unwrap().load_file(path).expect("load root");
        let mut pp = Preprocessor::new(&mut sess);
        let out = pp.run(root);
        let text = joined_token_text(&sess, &out);
        (text, cap.diagnostics())
    }

    fn run_source(dir: &Path, name: &str, source: &str)
        -> (String, Vec<crate::diagnostics::Diagnostic>)
    {
        let path = write_file(dir, name, source);
        let cap = CaptureEmitter::new();
        let mut sess =
            Session::with_handler(Options::default(), Handler::with_emitter(Box::new(cap.clone())));
        let root = sess.source_map.write().unwrap().load_file(&path).expect("load root");
        let mut pp = Preprocessor::new(&mut sess);
        let out = pp.run(root);
        let text = joined_token_text(&sess, &out);
        (text, cap.diagnostics())
    }

    #[test]
    fn acceptance_local_header_resolves_and_includes() {
        // main.c in tmp/ includes "util.h" sitting next to it. Must
        // resolve and its token stream must surface through process_include.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "util.h", "int util_marker;\n");
        let (mut sess, main_id, cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("\"util.h\"", false, span, main_id);

        // `util.h` tokenises to at least an `int` keyword → not empty.
        assert!(!tokens.is_empty(), "included tokens must be forwarded to caller");
        assert!(cap.diagnostics().is_empty(), "successful include must emit no diagnostics");
    }

    #[test]
    fn line_marker_filename_cannot_shadow_first_real_include() {
        let tmp = TempDir::new().unwrap();
        let header = write_file(
            tmp.path(),
            "decl.h",
            "#ifndef DECL_H\n#define DECL_H\nint declaration_from_real_header;\n#endif\n",
        );
        let p = header.to_string_lossy();
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            &format!("#line 7 \"{p}\"\n#include \"{p}\"\n#include \"{p}\"\n"),
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(text.matches("declaration_from_real_header").count(), 1, "{text}");
    }

    #[test]
    fn line_marker_filename_cannot_displace_loaded_real_header() {
        let tmp = TempDir::new().unwrap();
        let header = write_file(
            tmp.path(),
            "decl.h",
            "#ifndef DECL_H\n#define DECL_H\nint declaration_from_real_header;\n#endif\n",
        );
        let p = header.to_string_lossy();
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            &format!(
                "#include \"{p}\"\n#line 20 \"{p}\"\n#undef DECL_H\n#include \"{p}\"\n"
            ),
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(text.matches("declaration_from_real_header").count(), 2, "{text}");
    }

    #[test]
    fn line_marker_filename_does_not_hide_unterminated_guard() {
        let tmp = TempDir::new().unwrap();
        let header = write_file(
            tmp.path(),
            "unterminated.h",
            "#ifndef UNTERMINATED_H\n#define UNTERMINATED_H\nint from_unterminated_guard;\n",
        );
        let p = header.to_string_lossy();
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            &format!("#line 7 \"{p}\"\n#include \"{p}\"\n"),
        );
        assert!(text.contains("from_unterminated_guard"), "{text}");
        assert!(
            diagnostics.iter().any(|d| d.message.contains("missing `#endif`")),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn unguarded_header_line_directive_does_not_leak_to_later_include() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "repeat.h",
            "#ifdef MAP_LINES\n#line 1000\n#endif\n__LINE__\n",
        );
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            "#define MAP_LINES\n#include \"repeat.h\"\n#undef MAP_LINES\n#include \"repeat.h\"\n",
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(text, "1001 4", "{text}");
    }

    #[test]
    fn unguarded_header_filename_history_does_not_leak_to_later_include() {
        let tmp = TempDir::new().unwrap();
        let header = write_file(
            tmp.path(),
            "names.h",
            "#ifdef MAP_LINES\n#line 100 \"generated.h\"\n#endif\n#line 200\n__FILE__ __LINE__\n",
        );
        let p = header.to_string_lossy();
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            "#define MAP_LINES\n#include \"names.h\"\n#undef MAP_LINES\n#include \"names.h\"\n",
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(text, format!("\"generated.h\" 200 \"{p}\" 200"), "{text}");
    }

    #[test]
    fn repeated_header_lower_override_replaces_prior_inclusion_mapping() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "repeat.h",
            "#if !defined(FIRST_VISIT)\n#line 50\n#endif\n#ifdef MAP_LINES\n#line 1000\n#endif\n__LINE__\n",
        );
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            "#define MAP_LINES\n#define FIRST_VISIT\n#include \"repeat.h\"\n\
             #undef MAP_LINES\n#undef FIRST_VISIT\n#include \"repeat.h\"\n",
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(text, "1001 54", "{text}");
    }

    #[test]
    fn nested_include_keeps_parent_and_child_line_mappings() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "inner.h",
            "#line 200 \"inner_virtual.h\"\n__LINE__ __FILE__\n",
        );
        write_file(
            tmp.path(),
            "outer.h",
            "#line 100 \"outer_virtual.h\"\n__LINE__ __FILE__\n#include \"inner.h\"\n__LINE__ __FILE__\n",
        );
        let (text, diagnostics) = run_source(tmp.path(), "main.c", "#include \"outer.h\"\n");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(
            text,
            "100 \"outer_virtual.h\" 200 \"inner_virtual.h\" 102 \"outer_virtual.h\"",
            "{text}"
        );
    }

    #[test]
    fn acceptance_missing_system_header_emits_e0021() {
        // A non-existent `<...>` header with no matching include path must fail with
        // E0021, and the label must point at the `#include` span.
        let tmp = TempDir::new().unwrap();
        let (mut sess, main_id, cap) = seed_session(tmp.path(), Vec::new());
        let span = Span::new(main_id, BytePos(0), BytePos(31)); // `#include <rcc-missing-test.h>`
        let tokens = Preprocessor::new(&mut sess).process_include(
            "<rcc-missing-test.h>",
            true,
            span,
            main_id,
        );

        assert!(tokens.is_empty(), "failed include must contribute no tokens");
        let diags = cap.diagnostics();
        assert_eq!(diags.len(), 1, "exactly one diagnostic, got {diags:?}");
        let d = &diags[0];
        assert_eq!(d.code, Some(E0021), "E0021 required for missing header");
        assert!(
            d.message.contains("rcc-missing-test.h"),
            "diagnostic message should name the missing header, got {:?}",
            d.message
        );
        let primary = d.labels.iter().find(|l| l.primary).expect("E0021 has a primary label");
        assert_eq!(primary.span, span, "primary label must point at the #include line");
    }

    #[test]
    fn process_include_uses_cli_include_paths_for_system_form() {
        let src_dir = TempDir::new().unwrap();
        let inc_dir = TempDir::new().unwrap();
        write_file(inc_dir.path(), "ext.h", "int ext_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session(src_dir.path(), vec![inc_dir.path().to_path_buf()]);
        let span = dummy_span(main_id);
        let tokens = Preprocessor::new(&mut sess).process_include("<ext.h>", true, span, main_id);

        assert!(!tokens.is_empty());
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn process_include_uses_system_include_paths_for_system_form() {
        let src_dir = TempDir::new().unwrap();
        let sys_dir = TempDir::new().unwrap();
        write_file(sys_dir.path(), "sys-only.h", "int sys_marker;\n");
        let (mut sess, main_id, cap) =
            seed_session_with_system_paths(src_dir.path(), Vec::new(), vec![sys_dir.path().into()]);
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("<sys-only.h>", true, span, main_id);

        assert!(!tokens.is_empty());
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn cli_include_paths_precede_system_include_paths_for_same_header() {
        let src_dir = TempDir::new().unwrap();
        let user_dir = TempDir::new().unwrap();
        let sys_dir = TempDir::new().unwrap();
        write_file(user_dir.path(), "shadow.h", "int user_shadow;\n");
        write_file(sys_dir.path(), "shadow.h", "int system_shadow;\n");
        let (mut sess, main_id, cap) = seed_session_with_system_paths(
            src_dir.path(),
            vec![user_dir.path().into()],
            vec![sys_dir.path().into()],
        );
        let span = dummy_span(main_id);
        let tokens =
            Preprocessor::new(&mut sess).process_include("<shadow.h>", true, span, main_id);
        let text = joined_token_text(&sess, &tokens);

        assert!(text.contains("user_shadow"), "{text}");
        assert!(!text.contains("system_shadow"), "{text}");
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn process_include_finds_compiler_builtin_system_headers() {
        let src_dir = TempDir::new().unwrap();
        let (mut sess, main_id, cap) = seed_session(src_dir.path(), Vec::new());
        let span = dummy_span(main_id);
        let compiler_headers = ["stddef.h", "stdarg.h", "stdint.h", "stdbool.h", "iso646.h"];
        let token_headers = ["stddef.h", "stdarg.h", "stdint.h"];
        {
            let mut pp = Preprocessor::new(&mut sess);
            for header in compiler_headers {
                let tokens = pp.process_include(&format!("<{header}>"), true, span, main_id);
                if token_headers.contains(&header) {
                    assert!(!tokens.is_empty(), "compiler-owned {header} must contribute tokens");
                }
            }
        }

        assert!(cap.diagnostics().is_empty(), "compiler-owned include must not diagnose");
        let deps = sess.source_dependencies();
        for header in compiler_headers {
            assert!(
                deps.iter().any(|dep| dep.path.ends_with(Path::new(header)) && dep.system),
                "{header} must be recorded as a system dependency: {deps:?}"
            );
        }
    }

    #[test]
    fn process_include_resolves_session_virtual_files() {
        let (mut sess, _cap) = Session::for_test();
        let root = PathBuf::from("__rcc_vfs__");
        let main_path = root.join("main.c");
        let header_path = root.join("virtual.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"virtual.h\"\n"));
        sess.add_virtual_file(header_path.clone(), Arc::from("int from_virtual;\n"));
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = out
            .iter()
            .map(|tok| {
                let sm = sess.source_map.read().unwrap();
                let file = sm.file(tok.span.file);
                file.src[tok.span.lo.0 as usize..tok.span.hi.0 as usize].to_string()
            })
            .collect::<String>();

        assert_eq!(text, "intfrom_virtual;");
        assert!(sess.source_dependencies().iter().any(|dep| dep.path == header_path));
    }

    #[test]
    fn recursive_virtual_include_is_diagnosed_without_stack_overflow() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_vfs__");
        let main_path = root.join("main.c");
        let header_path = root.join("loop.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"loop.h\"\n"));
        sess.add_virtual_file(header_path.clone(), Arc::from("#include \"loop.h\"\nint after;\n"));
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);

        assert!(!out.is_empty(), "tokens after the recursive include should still recover");
        let diags = cap.diagnostics();
        assert_eq!(diags.len(), 1, "expected one include-cycle diagnostic: {diags:?}");
        assert_eq!(diags[0].code, Some(E0021));
        assert!(diags[0].message.contains("recursive include cycle"));
    }

    #[test]
    fn immediate_self_include_without_macro_mutation_is_cut() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_vfs__");
        let main_path = root.join("main.c");
        let header_path = root.join("self.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"self.h\"\n"));
        sess.add_virtual_file(
            header_path.clone(),
            Arc::from("#include \"self.h\"\nint after_self_include;\n"),
        );
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = joined_token_text(&sess, &out);

        assert_eq!(
            text.matches("after_self_include").count(),
            1,
            "plain self-inclusion must be cut before recursively duplicating the body: {text}"
        );
        let diags = cap.diagnostics();
        assert_eq!(diags.len(), 1, "expected one include-cycle diagnostic: {diags:?}");
        assert!(diags[0].message.contains("recursive include cycle"));
    }

    #[test]
    fn child_header_macro_mutation_unlocks_only_one_parent_reentry() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_vfs__");
        let main_path = root.join("main.c");
        let parent_path = root.join("parent.h");
        let child_path = root.join("child.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"parent.h\"\n"));
        sess.add_virtual_file(
            parent_path.clone(),
            Arc::from("#include \"child.h\"\n#include \"parent.h\"\nint parent_tail;\n"),
        );
        sess.add_virtual_file(child_path.clone(), Arc::from("#define CHILD_MUTATION 1\n"));
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = joined_token_text(&sess, &out);

        // The child's first definition changes macro state, so one parent
        // re-entry sees real progress. The repeated identical definition makes
        // no further progress, and the next re-entry repeats an active state.
        assert_eq!(
            text.matches("parent_tail").count(),
            2,
            "state-changing reentry must be bounded once macro state repeats: {text}"
        );
        let diags = cap.diagnostics();
        assert_eq!(diags.len(), 1, "expected one include-cycle diagnostic: {diags:?}");
        assert!(diags[0].message.contains("recursive include cycle"));
    }

    #[test]
    fn branching_self_include_is_cut_before_exponential_growth() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_vfs__");
        let main_path = root.join("main.c");
        let header_path = root.join("test.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"test.h\"\n"));
        sess.add_virtual_file(
            header_path.clone(),
            Arc::from(
                "#include \"test.h\"\n#include \"test.h\"\nint after_branching_self_include;\n",
            ),
        );
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = joined_token_text(&sess, &out);

        assert_eq!(
            text.matches("after_branching_self_include").count(),
            1,
            "no-progress branching self-include should be cut at the first recursive edge: {text}"
        );
        let diags = cap.diagnostics();
        assert!(
            !diags.is_empty()
                && diags.iter().all(|diag| diag.message.contains("recursive include cycle")),
            "expected only cycle diagnostics, got {diags:?}"
        );
    }

    #[test]
    fn finite_macro_controlled_self_include_is_allowed() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_self_include__");
        let main_path = root.join("main.c");
        let self_path = root.join("self.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"self.h\"\n"));
        sess.add_virtual_file(
            self_path.clone(),
            Arc::from(
                r#"
#if !defined(STEP)
#define STEP 0
#include "self.h"
#undef STEP
#define STEP 1
#include "self.h"
#elif STEP == 0
int first;
#elif STEP == 1
int second;
#endif
"#,
            ),
        );
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = out
            .iter()
            .map(|tok| {
                let sm = sess.source_map.read().unwrap();
                let file = sm.file(tok.span.file);
                file.src[tok.span.lo.0 as usize..tok.span.hi.0 as usize].to_string()
            })
            .collect::<String>();

        assert!(cap.diagnostics().is_empty(), "finite self-include must not diagnose");
        assert!(text.contains("intfirst;"), "first branch missing from {text}");
        assert!(text.contains("intsecond;"), "second branch missing from {text}");
    }

    #[test]
    fn cross_file_state_changing_reentry_finishes() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "a.h",
            "#if PHASE == 0\n\
             #undef PHASE\n\
             #define PHASE 1\n\
             #include \"b.h\"\n\
             #else\n\
             int finished;\n\
             #endif\n",
        );
        write_file(tmp.path(), "b.h", "#include \"a.h\"\n");
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            "#define PHASE 0\n#include \"a.h\"\n",
        );
        assert!(diagnostics.is_empty(), "unexpected diagnostics: {diagnostics:?}");
        assert_eq!(text.matches("finished").count(), 1, "{text}");
    }

    #[test]
    fn seventeen_step_conditional_self_include_finishes() {
        let tmp = TempDir::new().unwrap();
        let mut header = String::new();
        for step in 0..17 {
            let keyword = if step == 0 { "#if" } else { "#elif" };
            header.push_str(&format!(
                "{keyword} STEP == {step}\n\
                 #undef STEP\n\
                 #define STEP {next}\n\
                 #include \"repeat.h\"\n",
                next = step + 1,
            ));
        }
        header.push_str("#else\nint finished;\n#endif\n");
        write_file(tmp.path(), "repeat.h", &header);
        let (text, diagnostics) = run_source(
            tmp.path(),
            "main.c",
            "#define STEP 0\n#include \"repeat.h\"\n",
        );
        assert!(diagnostics.is_empty(), "unexpected diagnostics: {diagnostics:?}");
        assert_eq!(text.matches("finished").count(), 1, "{text}");
    }

    #[test]
    fn state_changing_recursion_stops_at_include_depth_budget() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "counter.h",
            "#if __COUNTER__ >= 0\n#include \"counter.h\"\n#else\n#error unreachable\n#endif\n",
        );
        let (_text, diagnostics) =
            run_source(tmp.path(), "main.c", "#include \"counter.h\"\n");
        assert_eq!(diagnostics.len(), 1, "expected one depth diagnostic: {diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("include nesting exceeds"),
            "unextinguished state-changing recursion must hit the resource budget: {:?}",
            diagnostics[0]
        );
        assert!(
            !diagnostics[0].message.contains("recursive include cycle"),
            "state-changing recursion is not a no-progress cycle: {:?}",
            diagnostics[0]
        );
    }

    #[test]
    fn finite_counter_branching_self_include_is_allowed() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "branch.h",
            "#if __COUNTER__ < 3\n\
             #include \"branch.h\"\n\
             #include \"branch.h\"\n\
             #else\n\
             int done;\n\
             #endif\n",
        );
        let (text, diagnostics) =
            run_source(tmp.path(), "main.c", "#include \"branch.h\"\n");
        assert!(diagnostics.is_empty(), "unexpected diagnostics: {diagnostics:?}");
        assert_eq!(text.matches("done").count(), 4, "{text}");
    }

    #[test]
    fn state_changing_branching_recursion_stops_at_include_depth_budget() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "branch.h",
            "#if __COUNTER__ >= 0\n\
             #include \"branch.h\"\n\
             #include \"branch.h\"\n\
             #endif\n",
        );
        let (_text, diagnostics) =
            run_source(tmp.path(), "main.c", "#include \"branch.h\"\n");
        assert_eq!(diagnostics.len(), 1, "expected one depth diagnostic: {diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("include nesting exceeds"),
            "branching state-changing recursion must hit the resource budget: {:?}",
            diagnostics[0]
        );
    }

    #[test]
    fn state_reverting_toggle_cycle_is_cut_as_no_progress() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "toggle.h",
            "#if defined(FLIP) && FLIP == 1\n\
             #undef FLIP\n\
             #define FLIP 0\n\
             #include \"toggle.h\"\n\
             #elif defined(FLIP) && FLIP == 0\n\
             #undef FLIP\n\
             #define FLIP 1\n\
             #include \"toggle.h\"\n\
             #else\n\
             #define FLIP 1\n\
             #include \"toggle.h\"\n\
             #endif\n",
        );
        let (_text, diagnostics) =
            run_source(tmp.path(), "main.c", "#include \"toggle.h\"\n");
        assert_eq!(diagnostics.len(), 1, "expected one cycle diagnostic: {diagnostics:?}");
        assert!(
            diagnostics[0].message.contains("recursive include cycle"),
            "returning to an active semantic state is a no-progress cycle: {:?}",
            diagnostics[0]
        );
    }

    #[test]
    fn libtommath_style_three_pass_self_include_is_allowed() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_libtommath_self_include__");
        let main_path = root.join("main.c");
        let class_path = root.join("tommath_class.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"tommath_class.h\"\n"));
        sess.add_virtual_file(
            class_path.clone(),
            Arc::from(
                r#"
#if !(defined(LTM1) && defined(LTM2) && defined(LTM3))
#define LTM_INSIDE
#if defined(LTM2)
#define LTM3
#endif
#if defined(LTM1)
#define LTM2
#endif
#define LTM1
int ltm_pass_marker;
#ifdef LTM_INSIDE
#undef LTM_INSIDE
#ifdef LTM3
#define LTM_LAST
#endif
#include "tommath_class.h"
#else
#define LTM_LAST
#endif
#else
int ltm_terminal_marker;
#endif
"#,
            ),
        );
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = joined_token_text(&sess, &out);

        assert!(cap.diagnostics().is_empty(), "diagnostics: {:?}", cap.diagnostics());
        assert_eq!(
            text.matches("ltm_pass_marker").count(),
            3,
            "expected exactly three LibTomMath macro-state passes: {text}"
        );
        assert!(text.contains("ltm_terminal_marker"), "terminal branch missing from {text}");
    }

    #[test]
    fn recursive_virtual_include_graph_deduplicates_cycle_diagnostics() {
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_fuzz_vfs__");
        let main_path = root.join("main.c");
        let test_path = root.join("test.h");
        let include1_path = root.join("include1.h");
        let include2_path = root.join("include2.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"test.h\"\n"));
        sess.add_virtual_file(
            test_path.clone(),
            Arc::from("#include \"include1.h\"\nint test_header;\n#include \"include2.h\"\n"),
        );
        sess.add_virtual_file(
            include1_path.clone(),
            Arc::from("#include \"test.h\"\nint include1_header;\n#include \"include2.h\"\n"),
        );
        sess.add_virtual_file(
            include2_path.clone(),
            Arc::from("#include \"test.h\"\nint include2_header;\n"),
        );
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);

        assert!(!out.is_empty(), "cycle recovery should keep non-include tokens");
        let diags = cap.diagnostics();
        assert!(
            (2..=3).contains(&diags.len()),
            "expected a small deduplicated diagnostic set, got {}: {diags:?}",
            diags.len()
        );
        assert!(
            diags.iter().all(|diag| diag.message.contains("recursive include cycle")),
            "all diagnostics should be cycle diagnostics: {diags:?}"
        );
    }

    #[test]
    fn process_include_registers_new_file_in_source_map() {
        // After a successful include, the loaded header must show up
        // in the SourceMap so its spans are renderable. Since task
        // 04-12 `run()` also seeds the map with synthetic files for
        // the C99 §6.10.8 predefined macros (`__STDC__` et al.), we
        // assert on the presence of the *included* path by name
        // rather than on the raw file count.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "util.h", "int x;\n");
        let (mut sess, main_id, _cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        Preprocessor::new(&mut sess).process_include("\"util.h\"", false, span, main_id);
        let expected = tmp.path().join("util.h");
        let registered = sess.source_map.read().unwrap().files().any(|f| f.name == expected);
        assert!(registered, "included file {expected:?} must be registered in the source map");
    }

    // ── 04-04 include-guard optimisation ────────────────────────────

    #[test]
    fn cross_file_mutual_include_through_completed_guards_is_silent() {
        // Real-world pattern from `curl/curl.h` ↔ `curl/multi.h`: the
        // outer header guards itself with `#ifndef A_H / #define A_H`,
        // includes a partner header, and the partner re-includes the
        // outer header. The guard symbol is already defined at the
        // recursive entry, so the cycle is benign — it must skip
        // silently without an E0021 diagnostic.
        let (mut sess, cap) = Session::for_test();
        let root = PathBuf::from("__rcc_mutual_guards__");
        let main_path = root.join("main.c");
        let a_path = root.join("a.h");
        let b_path = root.join("b.h");
        sess.add_virtual_file(main_path.clone(), Arc::from("#include \"a.h\"\n"));
        sess.add_virtual_file(
            a_path.clone(),
            Arc::from("#ifndef A_H\n#define A_H\nint a_marker;\n#include \"b.h\"\n#endif\n"),
        );
        sess.add_virtual_file(
            b_path.clone(),
            Arc::from("#ifndef B_H\n#define B_H\nint b_marker;\n#include \"a.h\"\n#endif\n"),
        );
        let main_id = sess.load_source_file(&main_path).expect("load virtual main");

        let out = Preprocessor::new(&mut sess).run(main_id);
        let text = joined_token_text(&sess, &out);

        assert!(
            cap.diagnostics().is_empty(),
            "guarded mutual include must not diagnose: {:?}",
            cap.diagnostics()
        );
        assert_eq!(
            text.matches("a_marker").count(),
            1,
            "outer header body must appear exactly once: {text}"
        );
        assert_eq!(
            text.matches("b_marker").count(),
            1,
            "partner header body must appear exactly once: {text}"
        );
    }

    #[test]
    fn guarded_header_is_skipped_on_repeat_include() {
        // Canonical guard shape: first inclusion yields tokens and
        // populates `include_guards`; a second inclusion of the same
        // file must return an empty token stream without re-lexing.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "ok.h", "#ifndef OK_H\n#define OK_H\nint ok;\n#endif\n");
        let (mut sess, main_id, cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let first = pp.process_include("\"ok.h\"", false, span, main_id);
        assert!(!first.is_empty(), "first inclusion must deliver the header tokens");
        assert_eq!(pp.include_guards.len(), 1, "guard must be cached after first inclusion");

        let second = pp.process_include("\"ok.h\"", false, span, main_id);
        assert!(second.is_empty(), "guarded re-include must contribute no tokens");
        assert!(cap.diagnostics().is_empty(), "skipping must not produce diagnostics");
    }

    // ── 04-05 `#pragma once` ────────────────────────────────────────

    #[test]
    fn pragma_once_header_skipped_on_repeat_include() {
        // Acceptance: a header marked `#pragma once`, included twice,
        // contributes tokens the first time and zero tokens the second
        // time. Verified via token count so the assertion mirrors the
        // `--emit=pp` byte-count check named in the task spec.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "once.h", "#pragma once\nint once_marker;\n");
        let (mut sess, main_id, cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let first = pp.process_include("\"once.h\"", false, span, main_id);
        assert!(!first.is_empty(), "first inclusion must deliver the header tokens");
        assert_eq!(pp.pragma_once.len(), 1, "`#pragma once` must be cached on first inclusion");

        let second = pp.process_include("\"once.h\"", false, span, main_id);
        assert!(
            second.is_empty(),
            "repeat include of a `#pragma once` header must contribute no tokens"
        );
        assert!(cap.diagnostics().is_empty(), "skipping must not produce diagnostics");
    }

    #[test]
    fn pragma_once_skipped_across_two_caller_files() {
        // Fixture per task spec: header is included from two different
        // caller files; the second inclusion is elided regardless of
        // which file issued it.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "once.h", "#pragma once\nint once_marker;\n");
        let sibling_path = write_file(tmp.path(), "sibling.c", "");
        let (mut sess, main_id, cap) = seed_session(tmp.path(), Vec::new());
        let sibling_id =
            sess.source_map.write().unwrap().load_file(&sibling_path).expect("load sibling.c");
        let mut pp = Preprocessor::new(&mut sess);

        let first = pp.process_include("\"once.h\"", false, dummy_span(main_id), main_id);
        assert!(!first.is_empty(), "first caller sees the header tokens");

        let second = pp.process_include("\"once.h\"", false, dummy_span(sibling_id), sibling_id);
        assert!(
            second.is_empty(),
            "a different caller including the same `#pragma once` header must skip"
        );
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn pragma_once_inside_inactive_conditional_is_not_cached() {
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "inactive.h",
            "#if 0\n#pragma once\n#endif\nint inactive_marker;\n",
        );
        let (mut sess, main_id, _cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let first = pp.process_include("\"inactive.h\"", false, span, main_id);
        assert!(!first.is_empty());
        assert!(pp.pragma_once.is_empty(),
            "a pragma in a skipped conditional group is inactive");
        let second = pp.process_include("\"inactive.h\"", false, span, main_id);
        assert!(!second.is_empty(),
            "the second inclusion must still process the header");
    }

    #[test]
    fn pragma_once_coexists_with_ifndef_guard() {
        // Acceptance: `#pragma once` and an explicit `#ifndef` guard
        // in the same file must not conflict. The file has both; the
        // second inclusion is still a no-op. Our `#pragma once` sits
        // before the `#ifndef`, which disqualifies the canonical
        // guard shape — exercising the independence of the two
        // caches.
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "combo.h",
            "#pragma once\n#ifndef COMBO_H\n#define COMBO_H\nint combo;\n#endif\n",
        );
        let (mut sess, main_id, cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let first = pp.process_include("\"combo.h\"", false, span, main_id);
        assert!(!first.is_empty());
        assert_eq!(pp.pragma_once.len(), 1, "`#pragma once` must be cached");

        let second = pp.process_include("\"combo.h\"", false, span, main_id);
        assert!(
            second.is_empty(),
            "combined `#pragma once` + `#ifndef` header must still skip on re-include"
        );
        assert!(cap.diagnostics().is_empty());
    }

    #[test]
    fn pragma_once_and_guard_caches_both_populated_when_both_shapes_match() {
        // When the `#pragma once` sits *inside* the `#ifndef` guard,
        // both detectors fire. The pragma cache must win the fast
        // path because it short-circuits unconditionally.
        let tmp = TempDir::new().unwrap();
        write_file(
            tmp.path(),
            "both.h",
            "#ifndef BOTH_H\n#define BOTH_H\n#pragma once\nint both;\n#endif\n",
        );
        let (mut sess, main_id, _cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let _ = pp.process_include("\"both.h\"", false, span, main_id);
        assert_eq!(pp.pragma_once.len(), 1, "pragma-once cache populated");
        assert_eq!(pp.include_guards.len(), 1, "include-guard cache populated");
    }

    #[test]
    fn header_without_pragma_once_is_not_cached() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "plain.h", "int plain_marker;\n");
        let (mut sess, main_id, _cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let _ = pp.process_include("\"plain.h\"", false, span, main_id);
        assert!(pp.pragma_once.is_empty(), "only files with `#pragma once` should be cached");
    }

    // ── detect_pragma_once (unit) ───────────────────────────────────

    #[test]
    fn detect_pragma_once_matches_canonical_form() {
        let src = "#pragma once\nint x;\n";
        let toks: Vec<PpToken> = crate::lexer::tokenize(FileId(0), src).collect();
        assert!(detect_pragma_once(&toks, src));
    }

    #[test]
    fn detect_pragma_once_anywhere_in_file() {
        // Mid-file occurrence still qualifies — unlike `#ifndef`
        // guards, `#pragma once` has no positional requirement.
        let src = "int x;\n#pragma once\nint y;\n";
        let toks: Vec<PpToken> = crate::lexer::tokenize(FileId(0), src).collect();
        assert!(detect_pragma_once(&toks, src));
    }

    #[test]
    fn detect_pragma_once_rejects_other_pragmas() {
        let src = "#pragma pack(1)\nint x;\n";
        let toks: Vec<PpToken> = crate::lexer::tokenize(FileId(0), src).collect();
        assert!(!detect_pragma_once(&toks, src));
    }

    #[test]
    fn detect_pragma_once_requires_hash_at_line_start() {
        // `x # pragma once` puts `#` mid-line — not a directive.
        let src = "x # pragma once\n";
        let toks: Vec<PpToken> = crate::lexer::tokenize(FileId(0), src).collect();
        assert!(!detect_pragma_once(&toks, src));
    }

    #[test]
    fn detect_pragma_once_empty_file_is_false() {
        assert!(!detect_pragma_once(&[], ""));
    }

    #[test]
    fn unguarded_header_is_processed_fully_each_time() {
        // `bad.h` has a stray declaration before `#ifndef` — the
        // guard pattern does NOT match, so the file must be processed
        // in full on every inclusion.
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), "bad.h", "int stray;\n#ifndef BAD_H\n#define BAD_H\n#endif\n");
        let (mut sess, main_id, _cap) = seed_session(tmp.path(), Vec::new());
        let span = dummy_span(main_id);
        let mut pp = Preprocessor::new(&mut sess);

        let first = pp.process_include("\"bad.h\"", false, span, main_id);
        assert!(pp.include_guards.is_empty(), "non-guard shape must not be cached");
        assert!(!first.is_empty());

        let second = pp.process_include("\"bad.h\"", false, span, main_id);
        assert_eq!(
            first.len(),
            second.len(),
            "unguarded header must produce identical token counts on each inclusion"
        );
    }
}
