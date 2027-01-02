//! Source-indexed diagnostic overrides for late-emitted frontend warnings.
//! The preprocessor supplies directive events in translation-unit byte order;
//! this module does not parse directives or decide macro attribution. State is
//! stored only at changes, not on tokens or IR instructions.

use super::{DiagnosticSeverity, ReportedDiagnostic, WarningPolicy};
use crate::pack::SourcePackPolicy;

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

    /// Apply a named source option consistently for internal and external CPP.
    /// Unknown groups are ignored here; reporting unsupported options belongs
    /// to the diagnostic-directive adapter. Positive conversion directives
    /// enable/promote both conversion leaf subwarnings like GCC; an ignored
    /// umbrella leaves its already-enabled leaf subwarnings untouched.
    pub fn set_option(&mut self, offset: usize, name: &str, setting: SourceWarningSetting)
        -> Result<(), &'static str>
    {
        let Some(group) = name.strip_prefix("-W") else { return Ok(()); };
        if !WarningPolicy::known_group(group) { return Ok(()); }
        self.set(offset, group, setting)?;
        if group == "conversion" && setting != SourceWarningSetting::Ignored {
            self.set(offset, "float-conversion", setting)?;
            self.set(offset, "sign-conversion", setting)?;
        }
        Ok(())
    }

    /// Read active directive lines preserved by an external preprocessor.
    /// The input must already be preprocessed; this does not evaluate macros
    /// or conditionals. No additional token scan on inputs without the word
    /// diagnostic or without any '#' byte. The ordinary parser remains
    /// responsible for lexical errors.
    pub fn from_preprocessed(source: &str) -> Self {
        let mut policy = Self::default();
        if !source.contains('#') || !source.contains("diagnostic") { return policy; }
        crate::lexer::visit_preprocessed_directives(source, |offset, line| {
            // The scanner visits directive ends monotonically. Only known
            // options are applied, so these operations cannot fail here.
            if line.contains("diagnostic") {
                let _ = policy.apply_directive(offset, line);
            }
        });
        policy
    }

    /// Decode the small directive grammar preserved in preprocessed text.
    pub fn apply_directive(&mut self, offset: usize, line: &str) -> Result<(), &'static str> {
        let Some(body) = line.strip_prefix('#') else { return Ok(()); };
        let mut parts = body.split_ascii_whitespace();
        if parts.next() != Some("pragma") || parts.next() != Some("GCC")
            || parts.next() != Some("diagnostic") { return Ok(()); }
        match (parts.next(), parts.next(), parts.next()) {
            (Some("push"), None, None) => self.push(offset),
            (Some("pop"), None, None) => self.pop_or_reset(offset),
            (Some(action), Some(quoted), None) => {
                let setting = match action {
                    "ignored" => SourceWarningSetting::Ignored,
                    "warning" => SourceWarningSetting::Warning,
                    "error" => SourceWarningSetting::Error,
                    _ => return Ok(()),
                };
                if let Some(name) = quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                    self.set_option(offset, name, setting)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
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

/// Shared directive-discovery result for raw/preprocessed source that needs
/// both warning overrides and pack alignment state. One tokenizer pass visits
/// ordered directive ends and feeds both policies; skip both when no '#' or
/// neither pragma keyword can introduce a matching directive.
#[derive(Debug, Clone, Default)]
pub struct SourcePolicies {
    warning: SourceWarningPolicy,
    pack: SourcePackPolicy,
}

impl SourcePolicies {
    pub fn from_preprocessed(source: &str) -> Self {
        let mut policies = Self::default();
        let need_warning = source.contains("diagnostic");
        let need_pack = source.contains("pack");
        if !source.contains('#') || (!need_warning && !need_pack) {
            return policies;
        }
        crate::lexer::visit_preprocessed_directives(source, |offset, line| {
            if need_warning && line.contains("diagnostic") {
                let _ = policies.warning.apply_directive(offset, line);
            }
            if need_pack && line.contains("pack") {
                let _ = policies.pack.apply_directive(offset, line);
            }
        });
        policies
    }

    pub fn warning(&self) -> &SourceWarningPolicy {
        &self.warning
    }

    pub fn pack(&self) -> &SourcePackPolicy {
        &self.pack
    }

    pub fn into_parts(self) -> (SourceWarningPolicy, SourcePackPolicy) {
        (self.warning, self.pack)
    }
}

#[cfg(test)]
#[path = "source_policy_tests.rs"]
mod tests;
