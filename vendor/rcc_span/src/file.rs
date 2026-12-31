//! Source file identity and contents.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

/// Opaque identifier for a `SourceFile` in the `SourceMap`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileId(pub u32);

impl FileId {
    /// Sentinel id used by `DUMMY_SP`. Never refers to a real file.
    pub const DUMMY: FileId = FileId(u32::MAX);
}

/// A single source file owned by the `SourceMap`.
#[derive(Debug)]
pub struct SourceFile {
    /// Id inside the source map.
    pub id: FileId,
    /// Logical file name (may be synthetic, e.g. `<stdin>`).
    pub name: PathBuf,
    /// File contents.
    pub src: Arc<str>,
    /// Cumulative byte offsets of every line start; `line_starts[0] == 0`.
    pub line_starts: Vec<u32>,
    /// Sparse physical excerpts retained after a completed streaming include.
    fragments: Option<Vec<(usize, Arc<str>)>>,
}

impl SourceFile {
    /// Build a new source file and precompute line starts.
    pub fn new(id: FileId, name: PathBuf, src: Arc<str>) -> Self {
        let mut line_starts = Vec::with_capacity(64);
        line_starts.push(0);
        for (i, b) in src.bytes().enumerate() {
            if b == b'\n' {
                let next = (i as u32).checked_add(1).expect("source file too large");
                line_starts.push(next);
            }
        }
        Self { id, name, src, line_starts, fragments: None }
    }

    /// A compacted file cannot be scanned again; its original coordinates
    /// and retained text are still valid for macro expansion/diagnostics.
    pub fn is_compacted(&self) -> bool {
        self.fragments.is_some()
    }

    fn fragment(&self, range: Range<usize>) -> Option<(usize, &Arc<str>)> {
        if let Some(fragments) = &self.fragments {
            let i = fragments.partition_point(|(start, _)| *start <= range.start);
            let (start, text) = fragments.get(i.checked_sub(1)?)?;
            (range.end <= *start + text.len()).then_some((*start, text))
        } else {
            Some((0, &self.src))
        }
    }

    /// Resolve original physical offsets in either full or compact storage.
    pub fn source_slice(&self, range: Range<usize>) -> Option<&str> {
        let (base, text) = self.fragment(range.clone())?;
        text.get(range.start.checked_sub(base)?..range.end.checked_sub(base)?)
    }

    /// An owned backing buffer and relative offsets for stable excerpts.
    pub fn source_origin(&self, range: Range<usize>) -> Option<(Arc<str>, usize, usize)> {
        let (base, text) = self.fragment(range.clone())?;
        let lo = range.start.checked_sub(base)?;
        let hi = range.end.checked_sub(base)?;
        text.get(lo..hi)?;
        Some((Arc::clone(text), lo, hi))
    }

    /// Keep only the physical lines covered by live spans. Overlapping
    /// regions share one allocation; the line-start index preserves
    /// original physical coordinates. Called only at a source boundary.
    pub(crate) fn compact(&mut self, spans: &[(usize, usize)]) {
        if self.is_compacted() { return; }
        let mut ranges: Vec<(usize, usize)> = spans.iter().map(|&(lo, hi)| {
            assert!(self.src.get(lo..hi).is_some(), "invalid live source span");
            let line = self.line_starts.partition_point(|&p| p as usize <= lo) - 1;
            let end_line = self.line_starts.partition_point(|&p| p as usize <= hi);
            let end = self.line_starts.get(end_line).map_or(self.src.len(), |&p| p as usize);
            (self.line_starts[line] as usize, end)
        }).collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in ranges {
            if let Some(last) = merged.last_mut() {
                if lo <= last.1 {
                    last.1 = last.1.max(hi);
                    continue;
                }
            }
            merged.push((lo, hi));
        }
        // If all lines remain live there is nothing to reclaim; retain the
        // old buffer without allocating a duplicate.
        if merged.as_slice() == [(0, self.src.len())] { return; }
        self.fragments = Some(merged.into_iter().map(|(lo, hi)| {
            (lo, Arc::from(&self.src[lo..hi]))
        }).collect());
        self.src = Arc::from("");
    }
}

