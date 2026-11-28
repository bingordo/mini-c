//! Source-indexed diagnostic overrides for late-emitted frontend warnings.
//! The preprocessor supplies directive events in translation-unit byte order;
//! this module does not parse directives or decide macro attribution. State is
//! stored only at changes, not on tokens or IR instructions.

use super::{DiagnosticSeverity, ReportedDiagnostic, WarningPolicy};

/// A pragma setting for an implemented warning group. Unlike command-line
/// -Wno-error, Warning explicitly enables the warning and fixes its severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceWarningSetting {
    Ignored,
    Warning,
    Error,
}

/// Ordered diagnostic state changes. Snapshots contain only group settings,
/// with None meaning inherit command-line policy. Nested push/pop restores
/// precisely the prior source state, including inherited settings.
#[derive(Debug, Clone, Default)]
pub struct SourceWarningPolicy {
    changes: Vec<(usize, Vec<Option<SourceWarningSetting>>)>,
    stack: Vec<Vec<Option<SourceWarningSetting>>>,
    last_event: Option<usize>,
}

impl SourceWarningPolicy {
    fn current(&self) -> Vec<Option<SourceWarningSetting>> {
        self.changes.last().map(|(_, state)| state.clone())
            .unwrap_or_else(|| vec![None; WarningPolicy::GROUPS.len()])
    }

    /// Check that events arrive in preprocessed byte order.
    fn check_offset(&self, offset: usize) -> Result<(), &'static str> {
        if self.last_event.is_some_and(|prior| prior > offset) {
            return Err("diagnostic pragma events out of source order");
        }
        Ok(())
    }

    /// Record only changed states; coalesce directives at the same position.
    fn record(&mut self, offset: usize, state: Vec<Option<SourceWarningSetting>>) {
        if self.current() == state { return; }
        if let Some((prior, previous)) = self.changes.last_mut() {
            if *prior == offset {
                *previous = state;
                return;
            }
        }
        self.changes.push((offset, state));
    }

    /// Save the current settings without altering warning behavior.
    pub fn push(&mut self, offset: usize) -> Result<(), &'static str> {
        self.check_offset(offset)?;
        self.stack.push(self.current());
        self.last_event = Some(offset);
        Ok(())
    }

    /// Restore the last pushed settings at the given source position.
    pub fn pop(&mut self, offset: usize) -> Result<(), &'static str> {
        self.check_offset(offset)?;
        let state = self.stack.pop().ok_or("diagnostic pop without matching push")?;
        self.record(offset, state);
        self.last_event = Some(offset);
        Ok(())
    }

    /// GCC-compatible pop: an unmatched pop restores the command-line state.
    pub fn pop_or_reset(&mut self, offset: usize) -> Result<(), &'static str> {
        self.check_offset(offset)?;
        let state = self.stack.pop().unwrap_or_else(|| vec![None; WarningPolicy::GROUPS.len()]);
        self.record(offset, state);
        self.last_event = Some(offset);
        Ok(())
    }

    /// Apply a setting to an implemented leaf warning group. Umbrella pragma
    /// expansion belongs to the directive adapter, not this storage layer.
    pub fn set(&mut self, offset: usize, group: &str, setting: SourceWarningSetting)
        -> Result<(), &'static str>
    {
        self.check_offset(offset)?;
        let index = WarningPolicy::GROUPS.iter().position(|name| *name == group)
            .ok_or("unknown diagnostic warning group")?;
        let mut state = self.current();
        state[index] = Some(setting);
        self.record(offset, state);
        self.last_event = Some(offset);
        Ok(())
    }

    /// Resolve using the diagnostic's original span, even if emitted after pop.
    pub fn resolve(&self, base: &WarningPolicy, report: &ReportedDiagnostic)
        -> Option<DiagnosticSeverity>
    {
        if report.severity != DiagnosticSeverity::Warning {
            return base.resolve(report);
        }
        if base.suppress_all { return None; }
        let group = report.warning_group?;
        let index = WarningPolicy::GROUPS.iter().position(|name| *name == group)?;
        let end = self.changes.partition_point(|(offset, _)| *offset <= report.diagnostic.span.lo);
        let setting = end.checked_sub(1).and_then(|i| self.changes[i].1[index]);
        match setting {
            Some(SourceWarningSetting::Ignored) => None,
            Some(SourceWarningSetting::Warning) => Some(DiagnosticSeverity::Warning),
            Some(SourceWarningSetting::Error) => Some(DiagnosticSeverity::Error),
            None => base.resolve(report),
        }
    }

    /// Enable producers that can be needed anywhere in the translation unit.
    /// Callers must filter the resulting reports with resolve and the original
    /// base policy; this conservative union is not a presentation policy.
    pub fn producer_policy(&self, base: &WarningPolicy) -> WarningPolicy {
        let mut policy = base.clone();
        if base.suppress_all { return policy; }
        for (index, group) in WarningPolicy::GROUPS.iter().enumerate() {
            if !base.enabled(group) && self.changes.iter().any(|(_, state)| {
                matches!(state[index], Some(SourceWarningSetting::Warning | SourceWarningSetting::Error))
            }) {
                policy.overrides.push(((*group).to_owned(), true));
            }
        }
        policy
    }
}

#[cfg(test)]
#[path = "source_policy_tests.rs"]
mod tests;
