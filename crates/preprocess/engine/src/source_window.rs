//! Borrowed source text with original physical byte coordinates.
use std::ops::Range;

#[derive(Clone, Copy)]
pub(crate) struct SourceWindow<'a> {
    text: &'a str,
    base: usize,
}

impl<'a> SourceWindow<'a> {
    pub(crate) fn new(text: &'a str, base: usize) -> Self {
        Self { text, base }
    }

    pub(crate) fn get(self, range: Range<usize>) -> Option<&'a str> {
        self.text.get(range.start.checked_sub(self.base)?..range.end.checked_sub(self.base)?)
    }

    pub(crate) fn slice(self, range: Range<usize>) -> &'a str {
        self.get(range).expect("token span outside active source window")
    }
}
