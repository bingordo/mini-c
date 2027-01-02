//! Source-indexed `#pragma pack` alignment state changes.
//!
//! Mirrors `diag::SourceWarningPolicy`: state is stored only at change sites,
//! not per token, and queried by the aggregate's byte offset in `sema`.

/// Ordered `#pragma pack` alignment cap changes across a translation unit.
/// `None` means natural alignment; `Some(n)` caps each struct/union member's
/// natural alignment to `n` bytes (for `n` in `{1, 2, 4, 8, 16}`). Both
/// `#pragma pack()` and `#pragma pack(0)` restore natural alignment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcePackPolicy {
    changes: Vec<(usize, Option<u64>)>,
    stack: Vec<Option<u64>>,
    last_event: Option<usize>,
}

impl SourcePackPolicy {
    fn current(&self) -> Option<u64> {
        self.changes.last().and_then(|(_, pack)| *pack)
    }

    fn check_offset(&self, offset: usize) -> Result<(), &'static str> {
        if self.last_event.is_some_and(|prior| prior > offset) {
            return Err("pack pragma events out of source order");
        }
        Ok(())
    }

    fn record(&mut self, offset: usize, pack: Option<u64>) {
        if self.current() == pack {
            return;
        }
        if let Some((prior, previous)) = self.changes.last_mut() {
            if *prior == offset {
                *previous = pack;
                return;
            }
        }
        self.changes.push((offset, pack));
    }

    /// Push the current pack alignment onto the stack and optionally set a new
    /// cap (`#pragma pack(push)` when `None`, `#pragma pack(push, N)` when `Some(N)`).
    pub fn push(&mut self, offset: usize, value: Option<u64>) -> Result<(), &'static str> {
        self.check_offset(offset)?;
        self.stack.push(self.current());
        if let Some(value) = value {
            self.record(offset, Some(value));
        }
        self.last_event = Some(offset);
        Ok(())
    }

    /// Restore the most recently pushed pack alignment, or reset to natural
    /// alignment if the stack is empty (`#pragma pack(pop)`).
    pub fn pop(&mut self, offset: usize) -> Result<(), &'static str> {
        self.check_offset(offset)?;
        let restored = self.stack.pop().flatten();
        self.record(offset, restored);
        self.last_event = Some(offset);
        Ok(())
    }

    /// Set the current pack alignment cap (`#pragma pack()` or
    /// `#pragma pack(0)` when `None`, `#pragma pack(N)` when `Some(N)`).
    pub fn set(&mut self, offset: usize, value: Option<u64>) -> Result<(), &'static str> {
        self.check_offset(offset)?;
        self.record(offset, value);
        self.last_event = Some(offset);
        Ok(())
    }

    /// Return the active pack alignment cap at `offset` in the translation unit.
    pub fn active_at(&self, offset: usize) -> Option<u64> {
        let end = self.changes.partition_point(|(pos, _)| *pos <= offset);
        end.checked_sub(1).and_then(|index| self.changes[index].1)
    }

    /// Collect active `#pragma pack` directives from raw or preprocessed source.
    /// Returns an empty policy without re-scanning when `"pack"` or `#` is absent.
    pub fn from_preprocessed(source: &str) -> Self {
        let mut policy = Self::default();
        if !source.contains('#') || !source.contains("pack") {
            return policy;
        }
        crate::lexer::visit_preprocessed_directives(source, |offset, line| {
            if line.contains("pack") {
                let _ = policy.apply_directive(offset, line);
            }
        });
        policy
    }

    /// Parse and apply a single `#pragma pack(...)` directive line at `offset`.
    pub fn apply_directive(&mut self, offset: usize, line: &str) -> Result<(), &'static str> {
        let Some(body) = line.strip_prefix('#') else { return Ok(()); };
        let body = body.trim_start();
        let Some(rest) = body.strip_prefix("pragma") else { return Ok(()); };
        if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
            return Ok(());
        }
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix("pack") else { return Ok(()); };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('(') else { return Ok(()); };
        let Some((args, _after)) = rest.split_once(')') else { return Ok(()); };
        let args = args.trim();
        if args.is_empty() {
            return self.set(offset, None);
        }
        if args == "pop" {
            return self.pop(offset);
        }
        if args == "push" {
            return self.push(offset, None);
        }
        if let Some(after_push) = args.strip_prefix("push") {
            let after_push = after_push.trim_start();
            if let Some(value_str) = after_push.strip_prefix(',') {
                return match parse_pack_value(value_str.trim()) {
                    Some(PackValue::Align(value)) => self.push(offset, Some(value)),
                    Some(PackValue::Reset) => {
                        self.push(offset, None)?;
                        self.set(offset, None)
                    }
                    None => Ok(()),
                };
            }
            return Ok(());
        }
        match parse_pack_value(args) {
            Some(PackValue::Align(value)) => self.set(offset, Some(value)),
            Some(PackValue::Reset) => self.set(offset, None),
            None => Ok(()),
        }
    }
}

enum PackValue {
    Align(u64),
    Reset,
}

fn parse_pack_value(text: &str) -> Option<PackValue> {
    let value = text.parse::<u64>().ok()?;
    match value {
        0 => Some(PackValue::Reset),
        1 | 2 | 4 | 8 | 16 => Some(PackValue::Align(value)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_push_pop_and_set_restore_state() {
        let mut policy = SourcePackPolicy::default();
        assert_eq!(policy.active_at(0), None);
        policy.push(10, Some(2)).unwrap();
        assert_eq!(policy.active_at(9), None);
        assert_eq!(policy.active_at(10), Some(2));
        policy.push(20, Some(1)).unwrap();
        assert_eq!(policy.active_at(20), Some(1));
        policy.push(30, None).unwrap(); // keeps 1 while pushing 1
        assert_eq!(policy.active_at(30), Some(1));
        policy.set(40, Some(4)).unwrap();
        assert_eq!(policy.active_at(40), Some(4));
        policy.pop(50).unwrap();
        assert_eq!(policy.active_at(50), Some(1));
        policy.pop(60).unwrap();
        assert_eq!(policy.active_at(60), Some(2));
        policy.pop(70).unwrap();
        assert_eq!(policy.active_at(70), None);
        // Unmatched pop resets to default.
        policy.set(80, Some(2)).unwrap();
        policy.pop(90).unwrap();
        assert_eq!(policy.active_at(90), None);
    }

    #[test]
    fn from_preprocessed_handles_whitespace_variants() {
        let src = "\
# pragma pack ( push , 1 )
struct a { long x; };
#pragma pack(pop)
struct b { long x; };
";
        let policy = SourcePackPolicy::from_preprocessed(src);
        let a = src.find("struct a").unwrap();
        let b = src.find("struct b").unwrap();
        assert_eq!(policy.active_at(a), Some(1));
        assert_eq!(policy.active_at(b), None);
    }

    #[test]
    fn apply_directive_pack_zero_resets_without_dropping_the_stack() {
        let mut policy = SourcePackPolicy::default();
        policy.apply_directive(10, "#pragma pack(1)").unwrap();
        assert_eq!(policy.active_at(10), Some(1));
        // Unrecognized numeric arguments leave the active cap unchanged.
        policy.apply_directive(20, "#pragma pack(3)").unwrap();
        policy.apply_directive(20, "#pragma pack(push, 3)").unwrap();
        assert_eq!(policy.active_at(20), Some(1));
        policy.apply_directive(30, "#pragma pack(push, 2)").unwrap();
        assert_eq!(policy.active_at(30), Some(2));
        policy.apply_directive(40, "#pragma pack(0)").unwrap();
        assert_eq!(policy.active_at(40), None);
        // The explicit zero reset did not pop the saved nested caps.
        policy.apply_directive(50, "#pragma pack(pop)").unwrap();
        assert_eq!(policy.active_at(50), Some(1));
        // A push with zero saves the current cap and resets to natural.
        policy.apply_directive(60, "#pragma pack(push, 0)").unwrap();
        assert_eq!(policy.active_at(60), None);
        policy.apply_directive(70, "#pragma pack(pop)").unwrap();
        assert_eq!(policy.active_at(70), Some(1));
        policy.apply_directive(80, "#pragma pack()").unwrap();
        assert_eq!(policy.active_at(80), None);
        assert_eq!(policy.active_at(79), Some(1));
    }

    #[test]
    fn leading_comments_do_not_hide_pack_directives() {
        let src = concat!(
            "/* leading */ #pragma pack(push, 1)\n",
            "struct A { char c; int i; };\n",
            "/* multi\n",
            "   line */ #pragma pack(push, 2)\n",
            "struct B { char c; int i; };\n",
            "// line comment\n",
            "#pragma pack(pop)\n",
            "struct C { char c; int i; };\n",
            "#pragma pack(pop)\n",
            "struct D { char c; int i; };\n",
        );
        let policy = SourcePackPolicy::from_preprocessed(src);
        for (name, expected) in [
            ("struct A", Some(1)), ("struct B", Some(2)),
            ("struct C", Some(1)), ("struct D", None),
        ] {
            assert_eq!(policy.active_at(src.find(name).unwrap()), expected, "{name}");
        }
        for text in [
            "int before; /* comment */ #pragma pack(1)\nstruct S { char c; int i; };\n",
            "int before; /* multi\nline */ #pragma pack(1)\nstruct S { char c; int i; };\n",
        ] {
            let policy = SourcePackPolicy::from_preprocessed(text);
            assert_eq!(policy.active_at(text.find("struct S").unwrap()), None, "{text}");
        }
        let after_line = "int before; /* multi\nline */\n#pragma pack(1)\nstruct S { char c; int i; };\n";
        let policy = SourcePackPolicy::from_preprocessed(after_line);
        assert_eq!(policy.active_at(after_line.find("struct S").unwrap()), Some(1));
    }

    #[test]
    fn from_preprocessed_pack_zero_restores_natural_alignment() {
        let src = "\
#pragma pack(1)
struct a { char c; int i; };
#pragma pack(0)
struct b { char c; int i; };
";
        let policy = SourcePackPolicy::from_preprocessed(src);
        let a = src.find("struct a").unwrap();
        let b = src.find("struct b").unwrap();
        assert_eq!(policy.active_at(a), Some(1));
        assert_eq!(policy.active_at(b), None);
    }
}
