//! Side table mapping expanded byte offsets to physical token spellings.
use std::{collections::{BTreeMap, VecDeque}, sync::Arc};

/// An invocation frame with source buffers independent of the CPP session.
#[derive(Debug, Clone)]
pub struct MacroOrigin {
    pub name: Arc<str>,
    pub invocation: SourceSite,
    pub definition: Option<SourceSite>,
    pub parent: Option<Arc<MacroOrigin>>,
}

#[derive(Debug, Clone)]
pub struct SourceSite {
    pub file: Arc<str>,
    pub line: usize,
    pub source: Arc<str>,
    pub start: usize,
    pub end: usize,
}

impl SourceSite {
    pub fn excerpt(&self) -> Option<(&str, usize, usize)> {
        excerpt_at(&self.source, self.start, self.end)
    }
}

// Preserve every physical line crossed by a token, plus the surrounding
// diagnostic line. The returned offsets are relative to the detached text.
fn snapshot_source(source: &str, lo: usize, hi: usize) -> Option<(Arc<str>, usize, usize)> {
    if hi < lo { return None; }
    let base = source.get(..lo)?.rfind('\n').map_or(0, |i| i + 1);
    let tail = source.get(hi..)?;
    let end = hi + tail.find('\n').unwrap_or(tail.len());
    Some((Arc::from(source.get(base..end)?), lo - base, hi - base))
}

impl SourceSite {
    fn detach(&mut self) {
        if let Some((source, start, end)) = snapshot_source(&self.source, self.start, self.end) {
            self.source = source;
            self.start = start;
            self.end = end;
        }
    }
}

// A retained diagnostic may have a deep expansion stack. Snapshot it
// iteratively so retaining a diagnostic does not require recursive walking.
fn detach_expansion(origin: &Arc<MacroOrigin>) -> Arc<MacroOrigin> {
    let mut frames = Vec::new();
    let mut frame = Some(origin.as_ref());
    while let Some(current) = frame {
        frames.push(current);
        frame = current.parent.as_deref();
    }
    let mut parent = None;
    for current in frames.into_iter().rev() {
        let mut detached = current.clone();
        detached.invocation.detach();
        if let Some(site) = detached.definition.as_mut() { site.detach(); }
        detached.parent = parent;
        parent = Some(Arc::new(detached));
    }
    parent.expect("nonempty macro expansion")
}

fn phase_one_byte(bytes: &[u8], at: usize) -> (u8, usize) {
    if bytes.get(at) == Some(&b'?') && bytes.get(at + 1) == Some(&b'?') {
        let mapped = match bytes.get(at + 2) {
            Some(b'=') => Some(b'#'), Some(b'/') => Some(b'\\'),
            Some(b'\'') => Some(b'^'), Some(b'(') => Some(b'['),
            Some(b')') => Some(b']'), Some(b'!') => Some(b'|'),
            Some(b'<') => Some(b'{'), Some(b'>') => Some(b'}'),
            Some(b'-') => Some(b'~'), _ => None,
        };
        if let Some(mapped) = mapped {
            return (mapped, 3);
        }
    }
    (bytes[at], 1)
}

fn splice_width(bytes: &[u8], at: usize) -> Option<usize> {
    let (ch, width) = phase_one_byte(bytes, at);
    if ch != b'\\' {
        return None;
    }
    match bytes.get(at + width) {
        Some(b'\n') => Some(width + 1),
        Some(b'\r') if bytes.get(at + width + 1) == Some(&b'\n') => Some(width + 2),
        _ => None,
    }
}

/// Map a logical (phase-1/2) byte offset inside a physical token spelling back
/// to the physical source byte boundary. Start boundaries skip following
/// splices to point at the first logical character; end boundaries stop
/// immediately after the last consumed logical character.
pub(crate) fn logical_physical_offset(
    raw: &str,
    logical_offset: usize,
    skip_splices_at_boundary: bool,
) -> usize {
    let bytes = raw.as_bytes();
    let mut physical = 0usize;
    let mut logical = 0usize;
    while physical < bytes.len() {
        if let Some(skip) = splice_width(bytes, physical) {
            physical += skip;
            continue;
        }
        if logical == logical_offset {
            return physical;
        }
        let (_, width) = phase_one_byte(bytes, physical);
        physical += width;
        logical += 1;
        if logical == logical_offset && !skip_splices_at_boundary {
            return physical;
        }
        if logical > logical_offset {
            return physical;
        }
    }
    physical
}

/// Physical bounds of a token after removing leading/internal splices and
/// phase-1 trigraph expansions. The supplied logical length is the stripped
/// spelling's byte length.
pub(crate) fn logical_physical_bounds(raw: &str, logical_len: usize) -> (usize, usize) {
    (
        logical_physical_offset(raw, 0, true),
        logical_physical_offset(raw, logical_len, false),
    )
}

fn excerpt_at(source: &str, lo: usize, hi: usize) -> Option<(&str, usize, usize)> {
    let before = source.get(..lo)?;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let line = source.get(line_start..)?.split('\n').next()?;
    let column = source.get(line_start..lo)?.chars().count() + 1;
    let end_column = source.get(lo..hi.min(line_start + line.len()))
        .map_or(column, |s| column + s.chars().count());
    Some((line, column, end_column))
}

#[derive(Debug, Clone)]
pub struct TokenOrigin {
    pub output_start: usize,
    pub output_end: usize,
    pub source: Arc<str>,
    pub source_start: usize,
    pub source_end: usize,
    pub file: Arc<str>,
    pub line: usize,
    /// Indexed physical column of the original token, in source-map units.
    pub column: usize,
    pub expansion: Option<Arc<MacroOrigin>>,
}

impl TokenOrigin {
    /// Resolve a range within this token, never across unrelated spellings.
    pub fn excerpt(&self, start: usize, end: usize) -> Option<(&str, usize, usize)> {
        let raw = self.source.get(self.source_start..self.source_end)?;
        let start_delta = start.checked_sub(self.output_start)?;
        let end_delta = end.min(self.output_end).checked_sub(self.output_start)?;
        let lo = self.source_start
            + logical_physical_offset(raw, start_delta, true);
        let hi = self.source_start
            + logical_physical_offset(raw, end_delta, false);
        excerpt_at(&self.source, lo, hi.min(self.source_end))
    }
}

/// Origins for active parser input plus explicitly retained old diagnostics.
/// The non-streaming consumer may continue to use this as an append-only map.
#[derive(Debug, Default)]
pub struct TokenOrigins {
    active: VecDeque<TokenOrigin>,
    retained: BTreeMap<usize, TokenOrigin>,
}

impl TokenOrigins {
    pub fn push(&mut self, origin: TokenOrigin) {
        self.active.push_back(origin);
    }

    pub fn lookup(&self, offset: usize) -> Option<&TokenOrigin> {
        let active = self.active.partition_point(|o| o.output_start <= offset)
            .checked_sub(1).and_then(|index| self.active.get(index))
            .filter(|origin| offset < origin.output_end);
        active.or_else(|| self.retained.range(..=offset).next_back()
            .map(|(_, origin)| origin).filter(|origin| offset < origin.output_end))
    }

    /// Retain the origin covering an outstanding diagnostic's starting
    /// offset. Store only its physical excerpt and expansion excerpts, not
    /// references which would keep an entire earlier source buffer alive.
    pub fn pin_offset(&mut self, offset: usize) {
        let Some(origin) = self.lookup(offset) else { return; };
        if self.retained.contains_key(&origin.output_start) { return; }
        let mut retained = origin.clone();
        if let Some((source, lo, hi)) = snapshot_source(
            &retained.source, retained.source_start, retained.source_end,
        ) {
            retained.source = source;
            retained.source_start = lo;
            retained.source_end = hi;
        }
        retained.expansion = retained.expansion.as_ref().map(detach_expansion);
        self.retained.insert(retained.output_start, retained);
    }

    /// Release consumed origins at a successful external-item boundary.
    /// Origins spanning the boundary (including unconsumed lookahead) stay
    /// active. The caller must pin any outstanding old diagnostics first.
    pub fn discard_before(&mut self, offset: usize) {
        // Span::default() is used by diagnostics without a specific location.
        // Preserve the existing first-token fallback without retaining its file.
        if self.active.front().is_some_and(|origin| origin.output_start == 0) {
            self.pin_offset(0);
        }
        while self.active.front().is_some_and(|origin| origin.output_end <= offset) {
            self.active.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_spelling_and_logical_line() {
        let mut origins = TokenOrigins::default();
        origins.push(TokenOrigin {
            output_start: 100, output_end: 103, source: "first\n\tbad;\n".into(),
            source_start: 7, source_end: 10, file: "virtual.c".into(), line: 42, column: 2, expansion: None,
        });
        let origin = origins.lookup(100).unwrap();
        assert_eq!(origin.excerpt(100, 103), Some(("\tbad;", 2, 5)));
        assert_eq!(origin.line, 42);
        assert_eq!(origin.column, 2);
        assert!(origins.lookup(103).is_none());
    }
    #[test]
    fn discards_consumed_origins_but_keeps_pinned_excerpts_and_lookahead() {
        let source: Arc<str> = Arc::from("first\nold token\nnext\n");
        let weak = Arc::downgrade(&source);
        let site = SourceSite {
            file: "physical.h".into(), line: 2, source: source.clone(), start: 6, end: 9,
        };
        let expansion = Arc::new(MacroOrigin {
            name: "M".into(), invocation: site.clone(), definition: Some(site), parent: None,
        });
        let mut origins = TokenOrigins::default();
        for (output_start, source_start, length) in [(0, 0, 5), (10, 6, 3), (14, 10, 5), (20, 16, 4)] {
            origins.push(TokenOrigin {
                output_start, output_end: output_start + length, source: source.clone(),
                source_start, source_end: source_start + length, file: "logical.c".into(),
                line: 2, column: 1,
                expansion: (output_start == 10).then(|| expansion.clone()),
            });
        }
        origins.pin_offset(11);
        origins.discard_before(20);
        assert!(origins.lookup(14).is_none());
        assert!(origins.lookup(20).is_some());
        assert_eq!(origins.lookup(11).unwrap().excerpt(11, 13), Some(("old token", 2, 4)));
        assert_eq!(origins.lookup(11).unwrap().expansion.as_ref().unwrap()
            .invocation.excerpt(), Some(("old token", 1, 4)));
        assert!(origins.lookup(0).is_some());
        assert_eq!(origins.active.len(), 1);
        assert_eq!(origins.retained.len(), 2);
        origins.discard_before(24);
        drop(expansion);
        drop(source);
        assert!(weak.upgrade().is_none(), "pinned excerpts must not retain whole files");
        assert_eq!(origins.lookup(10).unwrap().excerpt(10, 13), Some(("old token", 1, 4)));
    }

    #[test]
    fn pinned_spliced_token_preserves_physical_line_selection() {
        let mut origins = TokenOrigins::default();
        origins.push(TokenOrigin {
            output_start: 20, output_end: 28, source: "prefix\nab\\\ncd ef\ntail".into(),
            source_start: 7, source_end: 13, file: "root.c".into(),
            line: 2, column: 1, expansion: None,
        });
        let before = origins.lookup(24).unwrap().excerpt(24, 26)
            .map(|(line, lo, hi)| (line.to_owned(), lo, hi));
        origins.pin_offset(24);
        origins.discard_before(28);
        let after = origins.lookup(24).unwrap().excerpt(24, 26)
            .map(|(line, lo, hi)| (line.to_owned(), lo, hi));
        assert_eq!(after, before);
        assert!(after.is_some());
    }

}

#[cfg(test)]
mod splice_mapping_tests {
    use super::*;

    #[test]
    fn logical_offsets_map_across_leading_internal_and_trigraph_splices() {
        let raw = "\\\nvar\\\r\nia??/\nble";
        assert_eq!(logical_physical_bounds(raw, 8), (2, 17));
        for (offset, start, end) in [
            (0, 2, 2),
            (1, 3, 3),
            (3, 8, 5),
            (5, 14, 10),
            (8, 17, 17),
        ] {
            assert_eq!(logical_physical_offset(raw, offset, true), start,
                "start offset {offset}");
            assert_eq!(logical_physical_offset(raw, offset, false), end,
                "end offset {offset}");
        }
    }

    #[test]
    fn spliced_token_excerpts_select_the_physical_continuation_line() {
        let raw = "\\\nvar\\\r\nia??/\nble";
        let origin = TokenOrigin {
            output_start: 100, output_end: 108,
            source: Arc::from(raw), source_start: 2, source_end: 17,
            file: "root.c".into(), line: 2, column: 1, expansion: None,
        };
        assert_eq!(origin.excerpt(100, 102), Some(("var\\\r", 1, 3)));
        assert_eq!(origin.excerpt(103, 105), Some(("ia??/", 1, 3)));
        assert_eq!(origin.excerpt(105, 108), Some(("ble", 1, 4)));
    }
}
