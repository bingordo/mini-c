//! Source file identity and contents.

use std::ops::Range;
use std::hash::{DefaultHasher, Hash, Hasher};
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
    /// Full file contents for the compatibility path; streamed or compacted
    /// files use physical windows accessed through `source_slice`.
    pub src: Arc<str>,
    /// Cumulative byte offsets of every line start; `line_starts[0] == 0`.
    pub line_starts: Vec<u32>,
    /// Sparse physical excerpts retained after a completed streaming include.
    fragments: Option<Vec<(usize, Arc<str>)>>,
    stream_end: Option<usize>,
    stream_windows: Vec<(usize, usize, u64)>,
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
        Self { id, name, src, line_starts, fragments: None, stream_end: None, stream_windows: Vec::new() }
    }

    /// A compacted file cannot be scanned again; its original coordinates
    /// and retained text are still valid for macro expansion/diagnostics.
    pub fn is_compacted(&self) -> bool {
        self.fragments.is_some() && self.stream_end.is_none()
    }

    /// Whether this physical file is being supplied in lexical windows.
    pub fn is_streaming(&self) -> bool { self.stream_end.is_some() }

    pub(crate) fn new_stream(id: FileId, name: PathBuf) -> Self {
        let mut file = Self::new(id, name, Arc::from(""));
        file.fragments = Some(Vec::new());
        file.stream_end = Some(0);
        file
    }

    pub(crate) fn append_window(&mut self, base: usize, text: Arc<str>) -> Result<(), &'static str> {
        let end = self.stream_end.ok_or("not a streaming source")?;
        let new_end = base.checked_add(text.len()).ok_or("source offset overflow")?;
        if new_end > u32::MAX as usize { return Err("source exceeds 32-bit physical offsets"); }
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let hash = hasher.finish();
        if base < end {
            // Recursive inclusion may revisit an already retired window.
            // Preserve the original line index; verify the re-read layout.
            let i = self.stream_windows.binary_search_by_key(&base, |window| window.0)
                .map_err(|_| "source window changed during recursive inclusion")?;
            if self.stream_windows[i] != (base, new_end, hash) {
                return Err("source changed during recursive inclusion");
            }
            let fragments = self.fragments.as_mut().expect("stream storage");
            match fragments.binary_search_by_key(&base, |fragment| fragment.0) {
                Ok(_) => {},
                Err(i) => fragments.insert(i, (base, text)),
            }
            return Ok(());
        }
        if base != end { return Err("noncontiguous streaming source"); }
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' { self.line_starts.push((base + index + 1) as u32); }
        }
        self.fragments.as_mut().expect("stream storage").push((base, text));
        self.stream_windows.push((base, new_end, hash));
        self.stream_end = Some(new_end);
        Ok(())
    }

    /// Largest completed window end and next known end after the consumed position.
    pub fn stream_frontier(&self, consumed: usize) -> (usize, Option<usize>) {
        let i = self.stream_windows.partition_point(|window| window.1 <= consumed);
        (i.checked_sub(1).map_or(0, |i| self.stream_windows[i].1),
         self.stream_windows.get(i).map(|window| window.1))
    }

    pub(crate) fn retire_windows(&mut self, consumed: usize, live: &[(usize, usize)]) {
        if !self.is_streaming() { return; }
        self.fragments.as_mut().expect("stream storage").retain(|(base, text)| {
            let end = *base + text.len();
            end > consumed || live.iter().any(|&(lo, hi)| {
                lo < end && (hi > *base || (lo == hi && lo >= *base))
            })
        });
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
        let streaming = self.is_streaming();
        let mut ranges: Vec<(usize, usize)> = spans.iter().filter_map(|&(lo, hi)| {
            // Empty synthetic definition spans need no backing text. All
            // nonempty live spans must still be present.
            let Some((base, text)) = self.fragment(lo..hi) else {
                assert_eq!(lo, hi, "invalid live source span");
                return None;
            };
            assert!(text.get(lo - base..hi - base).is_some(), "invalid live source span");
            let line = self.line_starts.partition_point(|&p| p as usize <= lo) - 1;
            let end_line = self.line_starts.partition_point(|&p| p as usize <= hi);
            let fragment_end = base + text.len();
            let end = self.line_starts.get(end_line).map_or(fragment_end, |&p| p as usize)
                .min(fragment_end);
            Some(((self.line_starts[line] as usize).max(base), end))
        }).collect();
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in ranges {
            if let Some(last) = merged.last_mut() {
                // Adjacent streamed windows are independent backing
                // allocations, even if their offsets are contiguous.
                if lo < last.1 || (!streaming && lo == last.1) {
                    last.1 = last.1.max(hi);
                    continue;
                }
            }
            merged.push((lo, hi));
        }
        // If all lines remain live in a contiguous file, there is nothing
        // to reclaim; retain the old buffer without allocating a duplicate.
        if !streaming && merged.as_slice() == [(0, self.src.len())] { return; }
        self.fragments = Some(merged.into_iter().map(|(lo, hi)| {
            (lo, Arc::from(self.source_slice(lo..hi).expect("live source excerpt")))
        }).collect());
        self.src = Arc::from("");
        // A completed stream cannot be reopened under the same FileId:
        // surviving macro spans refer to this immutable sparse snapshot.
        self.stream_end = None;
        self.stream_windows.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_stream_keeps_excerpts_in_adjacent_windows() {
        let mut file = SourceFile::new_stream(FileId(0), PathBuf::from("header.h"));
        let a: Arc<str> = Arc::from("ignore\n#define A 1\n");
        let b: Arc<str> = Arc::from("#define B 2\nignore\n");
        let a_len = a.len();
        let weak_a = Arc::downgrade(&a);
        let weak_b = Arc::downgrade(&b);
        file.append_window(0, a).unwrap();
        file.append_window(a_len, b).unwrap();
        file.compact(&[(17, 18), (a_len + 10, a_len + 11)]);
        assert!(file.is_compacted());
        assert_eq!(file.source_slice(17..18), Some("1"));
        assert_eq!(file.source_slice(a_len + 10..a_len + 11), Some("2"));
        assert!(weak_a.upgrade().is_none());
        assert!(weak_b.upgrade().is_none());
        assert_eq!(file.line_starts, [0, 7, 19, 31, 38]);
    }
}
