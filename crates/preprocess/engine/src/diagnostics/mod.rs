//! Preprocessing diagnostics and warning policy.
//!
//! Analogous to `rustc_errors`. Front-ends build `Diagnostic`s through a
//! `DiagnosticBuilder` and hand them to a `Handler`, which fans them out to
//! one or more `Emitter`s. Emitters format and print (or capture) them.

use crate::span::Span;
use mini_c_syntax::diag::DiagnosticSeverity;

mod builder;
pub mod codes;
mod emitter;
mod handler;
mod warning;

pub use builder::DiagnosticBuilder;
pub use emitter::{include_chain_notes, CaptureEmitter, Emitter, StderrEmitter};
pub use handler::Handler;
pub use warning::{
    wall_warning_names, warning_category, wextra_warning_names, WarningCategory, WarningConfig,
};

/// Severity level of a `Diagnostic`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Level {
    /// A fatal or non-fatal error; counted toward the error count.
    Error,
    /// A warning; does not fail the compilation by itself.
    Warning,
    /// An informational note attached (usually) to another diagnostic.
    Note,
    /// A suggestion to the user.
    Help,
    /// Internal compiler error.
    Bug,
}

impl Level {
    /// Map engine-specific presentation levels to the shared frontend
    /// severity without losing the original Help/Bug tag on the diagnostic.
    pub const fn severity(self) -> DiagnosticSeverity {
        match self {
            Self::Error | Self::Bug => DiagnosticSeverity::Error,
            Self::Warning => DiagnosticSeverity::Warning,
            Self::Note | Self::Help => DiagnosticSeverity::Note,
        }
    }
}

/// A span with an optional message, rendered as a labelled arrow.
#[derive(Clone, Debug)]
pub struct Label {
    /// Primary span the label points at.
    pub span: Span,
    /// Short message rendered next to the span.
    pub message: String,
    /// Whether this is the primary span of the diagnostic.
    pub primary: bool,
}

/// A fully-built diagnostic. Prefer constructing through `DiagnosticBuilder`.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    /// Severity.
    pub level: Level,
    /// Stable compiler-error code, e.g. `E0001`. Optional.
    pub code: Option<&'static str>,
    /// Main message shown in the header.
    pub message: String,
    /// Labelled spans pointing into source.
    pub labels: Vec<Label>,
    /// Notes shown after the labels.
    pub notes: Vec<String>,
    /// Help / suggestion lines.
    pub help: Vec<String>,
}
