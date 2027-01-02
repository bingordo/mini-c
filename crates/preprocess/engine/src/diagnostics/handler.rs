//! `Handler`: owns emitters and tracks diagnostic counts.

use crate::span::Span;
use mini_c_syntax::diag::DiagnosticSeverity;

use crate::diagnostics::builder::DiagnosticBuilder;
use crate::diagnostics::emitter::Emitter;
use crate::diagnostics::{Diagnostic, Level, WarningConfig};

#[derive(Clone, Debug)]
struct WarningConfigEvent {
    span: Span,
    config: WarningConfig,
}

/// Central diagnostic sink. Crates receive `&mut Handler` (usually through
/// `Session`) and build diagnostics via [`DiagnosticBuilder`].
pub struct Handler {
    emitter: Box<dyn Emitter>,
    error_count: u32,
    warning_count: u32,
    warning_config: WarningConfig,
    warning_config_events: Vec<WarningConfigEvent>,
}

impl Handler {
    /// Build a handler around a custom emitter.
    pub fn with_emitter(emitter: Box<dyn Emitter>) -> Self {
        Self {
            emitter,
            error_count: 0,
            warning_count: 0,
            warning_config: WarningConfig::default(),
            warning_config_events: Vec::new(),
        }
    }

    /// Number of `Level::Error` or `Level::Bug` diagnostics emitted so far.
    pub fn error_count(&self) -> u32 {
        self.error_count
    }

    /// Number of `Level::Warning` diagnostics emitted so far.
    pub fn warning_count(&self) -> u32 {
        self.warning_count
    }

    /// Whether compilation should be considered failed.
    pub fn has_errors(&self) -> bool {
        self.error_count > 0
    }

    /// Replace the warning filtering/promotion policy.
    pub fn set_warning_config(&mut self, config: WarningConfig) {
        self.warning_config = config;
        self.warning_config_events.clear();
    }

    /// Return the active warning filtering/promotion policy.
    #[must_use]
    pub fn warning_config(&self) -> &WarningConfig {
        &self.warning_config
    }

    /// Record a source-positioned warning policy update.
    ///
    /// Later warnings whose primary span is in the same file and starts after
    /// `span` use this policy snapshot instead of the baseline command-line
    /// policy. This is used for `#pragma GCC diagnostic ...`, whose effects
    /// are source-order dependent but whose consumers often run in later
    /// compiler phases.
    pub fn record_warning_config_at(&mut self, span: Span, config: WarningConfig) {
        self.warning_config_events.push(WarningConfigEvent { span, config });
    }

    /// Low-level emit. Prefer the builder API.
    pub fn emit(&mut self, d: &Diagnostic) {
        let warning_config =
            if d.level == Level::Warning { Some(self.warning_config_for(d).clone()) } else { None };
        if let Some(config) = warning_config.as_ref() {
            if !config.should_emit_warning(d.code) {
                return;
            }
            if config.promotes_warning_to_error(d.code) {
                let mut promoted = d.clone();
                promoted.level = Level::Error;
                self.error_count += 1;
                self.emitter.emit(&promoted);
                return;
            }
        }
        match d.level.severity() {
            DiagnosticSeverity::Error => self.error_count += 1,
            DiagnosticSeverity::Warning => self.warning_count += 1,
            DiagnosticSeverity::Note => {}
        }
        self.emitter.emit(d);
    }

    /// Start an error diagnostic.
    pub fn struct_err(&mut self, span: Span, msg: impl Into<String>) -> DiagnosticBuilder<'_> {
        DiagnosticBuilder::new(self, Level::Error, msg).primary(span, "")
    }

    /// Start a warning diagnostic.
    pub fn struct_warn(&mut self, span: Span, msg: impl Into<String>) -> DiagnosticBuilder<'_> {
        DiagnosticBuilder::new(self, Level::Warning, msg).primary(span, "")
    }

    /// Start a plain (unspanned) error.
    pub fn err(&mut self, msg: impl Into<String>) -> DiagnosticBuilder<'_> {
        DiagnosticBuilder::new(self, Level::Error, msg)
    }

    fn warning_config_for(&self, d: &Diagnostic) -> &WarningConfig {
        let Some(primary) = d.labels.iter().find(|label| label.primary)
            .or_else(|| d.labels.first()).map(|label| label.span) else {
            return &self.warning_config;
        };
        let mut selected = &self.warning_config;
        let mut selected_pos = None;
        for event in &self.warning_config_events {
            if event.span.file == primary.file
                && event.span.lo <= primary.lo
                && selected_pos.is_none_or(|pos| event.span.lo >= pos)
            {
                selected = &event.config;
                selected_pos = Some(event.span.lo);
            }
        }
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{codes, CaptureEmitter};
    use crate::span::{BytePos, FileId};

    #[test]
    fn shared_severity_counts_bug_and_help_consistently() {
        let cap = CaptureEmitter::new();
        let mut handler = Handler::with_emitter(Box::new(cap.clone()));
        for level in [Level::Error, Level::Bug, Level::Warning, Level::Note, Level::Help] {
            DiagnosticBuilder::new(&mut handler, level, "message").emit();
        }
        assert_eq!(handler.error_count(), 2);
        assert_eq!(handler.warning_count(), 1);
        assert_eq!(cap.diagnostics().len(), 5);
    }

    #[test]
    fn positioned_warning_uses_primary_not_first_secondary_label() {
        let cap = CaptureEmitter::new();
        let mut handler = Handler::with_emitter(Box::new(cap.clone()));
        let mut policy = WarningConfig::default();
        policy.disable_warning("gnu-statement-expression");
        let primary = Span::new(FileId(1), BytePos(20), BytePos(21));
        let secondary = Span::new(FileId(2), BytePos(0), BytePos(1));
        handler.record_warning_config_at(Span::new(FileId(1), BytePos(10), BytePos(11)), policy);
        DiagnosticBuilder::new(&mut handler, Level::Warning, "extension")
            .code(codes::W0013).label(secondary, "related")
            .primary(primary, "location").emit();
        assert!(cap.diagnostics().is_empty());
    }
}
