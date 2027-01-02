//! Byte-based source positions, with line/column conversion for diagnostics.

/// Byte offsets immediately following physical LF characters. The first
/// line's offset (zero) is supplied by the caller, allowing streamed windows
/// to extend an existing line index without introducing synthetic boundaries.
pub fn newline_offsets(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.bytes().enumerate().filter_map(|(index, byte)| (byte == b'\n').then_some(index + 1))
}

/// Zero-based index of the physical line containing this byte position.
/// Line offsets must be sorted and include the initial zero.
pub fn physical_line_index<T: Ord>(line_starts: &[T], offset: T) -> usize {
    line_starts.partition_point(|start| *start <= offset).saturating_sub(1)
}

#[derive(Debug, Clone)]
pub struct SourceFile<'a> {
    pub name: &'a str,
    pub text: &'a str,
    line_starts: Vec<usize>,
}
impl<'a> SourceFile<'a> {
    pub fn new(name: &'a str, text: &'a str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(newline_offsets(text));
        Self {
            name,
            text,
            line_starts,
        }
    }
    /// Return the original physical line, including its newline if present.
    pub fn line_text(&self, line: usize) -> Option<&'a str> {
        let index = line.checked_sub(1)?;
        let start = *self.line_starts.get(index)?;
        let end = self.line_starts.get(index + 1).copied().unwrap_or(self.text.len());
        self.text.get(start..end)
    }

    /// Returns 1-based line and UTF-8 character column for a byte offset.
    pub fn location(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.text.len());
        let mut offset = offset;
        while !self.text.is_char_boundary(offset) {
            offset -= 1;
        }
        let line_index = physical_line_index(&self.line_starts, offset);
        let start = self.line_starts[line_index];
        (line_index + 1, self.text[start..offset].chars().count() + 1)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_line_offsets_include_trailing_empty_line_and_ignore_cr() {
        let text = "a\r\nβ\n";
        let mut starts = vec![0];
        starts.extend(newline_offsets(text));
        assert_eq!(starts, [0, 3, 6]);
        for (offset, line) in [(0, 0), (2, 0), (3, 1), (4, 1), (6, 2)] {
            assert_eq!(physical_line_index(&starts, offset), line);
            assert_eq!(physical_line_index(&[0u32, 3, 6], offset as u32), line);
        }
    }

    #[test]
    fn lines_and_utf8() {
        let f = SourceFile::new("x.c", "a\nβz");
        assert_eq!(f.location(0), (1, 1));
        assert_eq!(f.location(2), (2, 1));
        assert_eq!(f.location(4), (2, 2));
    }
}
