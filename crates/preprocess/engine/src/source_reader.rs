//! Incrementally read physical lines and tokenize at complete logical-line
//! boundaries using the existing lexer. A split inside a splice or block
//! comment is not a boundary. Retry with geometrically larger windows for
//! an unusually long active logical line; do not introduce a second lexer.
use std::collections::VecDeque;
use std::io::{BufRead, Read};
use std::sync::{Arc, RwLock};

use crate::diagnostics::Diagnostic;
use crate::lexer::{PpToken, PpTokenKind, Tokenizer};
use crate::span::{BytePos, FileId, SourceMap, Span};

const WINDOW_BYTES: usize = 64 * 1024;

pub(crate) struct SourceReader<R> {
    reader: R,
    map: Arc<RwLock<SourceMap>>,
    file: FileId,
    offset: usize,
    pending: VecDeque<PpToken>,
    eof: bool,
    error: Option<String>,
    first_invalid_ucn: Option<Span>,
    diagnostics: Vec<Diagnostic>,
    target: usize,
    raw_bytes: usize,
    byte_limit: usize,
}

impl<R: BufRead> SourceReader<R> {
    pub(crate) fn new(reader: R, map: Arc<RwLock<SourceMap>>, file: FileId) -> Self {
        Self {
            reader, map, file, offset: 0, pending: VecDeque::new(),
            eof: false, error: None, first_invalid_ucn: None, diagnostics: Vec::new(),
            target: WINDOW_BYTES, raw_bytes: 0, byte_limit: usize::MAX,
        }
    }

    fn adjust(&self, mut span: Span) -> Span {
        span.lo = BytePos((self.offset + span.lo.0 as usize) as u32);
        span.hi = BytePos((self.offset + span.hi.0 as usize) as u32);
        span
    }

    pub(crate) fn with_byte_limit(mut self, limit: usize) -> Self { self.byte_limit = limit; self }
    pub(crate) fn set_byte_limit(&mut self, limit: usize) { self.byte_limit = limit; }
    pub(crate) fn has_error(&self) -> bool { self.error.is_some() }
    pub(crate) fn raw_bytes(&self) -> usize { self.raw_bytes }

    pub(crate) fn first_invalid_ucn(&self) -> Option<Span> { self.first_invalid_ucn }
    pub(crate) fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }
    pub(crate) fn take_error(&mut self) -> Option<String> { self.error.take() }

    fn fill(&mut self) -> Result<(), String> {
        let mut bytes = Vec::with_capacity(self.target);
        let mut target = self.target;
        loop {
            while bytes.len() < target && !self.eof {
                let remaining = self.byte_limit.saturating_sub(self.raw_bytes);
                let read = self.reader.by_ref().take(remaining.saturating_add(1) as u64)
                    .read_until(b'\n', &mut bytes).map_err(|e| e.to_string())?;
                self.raw_bytes = self.raw_bytes.saturating_add(read);
                if self.raw_bytes > self.byte_limit { return Err("preprocessing source byte limit exceeded".into()); }
                // read_until stops at a newline, EOF, or the bounded
                // sentinel (already rejected above). A non-newline tail
                // is therefore final, even if it is larger than target.
                self.eof = read == 0 || bytes.last() != Some(&b'\n');
            }
            if bytes.is_empty() { return Ok(()); }
            let text = crate::source_charset::decode_source_bytes(&bytes);
            let end = self.offset.checked_add(text.len()).ok_or("source offset overflow")?;
            if end > u32::MAX as usize { return Err("source exceeds 32-bit physical offsets".into()); }
            let mut lexer = Tokenizer::new(self.file, &text);
            let mut tokens: Vec<PpToken> = lexer.by_ref().collect();
            let complete_line = tokens.last().is_some_and(|token|
                token.kind == PpTokenKind::Newline && token.span.hi.0 as usize == text.len());
            if !self.eof && !complete_line {
                target = bytes.len().saturating_mul(2);
                continue;
            }
            // Every later window starts immediately after a newline; give
            // its first token the same leading-whitespace state a contiguous
            // tokenizer would have carried across the window boundary.
            if self.offset != 0 {
                if let Some(first) = tokens.first_mut() {
                    first.leading_ws = true;
                }
            }
            if self.first_invalid_ucn.is_none() {
                self.first_invalid_ucn = lexer.first_invalid_ucn().map(|span| self.adjust(span));
            }
            for mut diagnostic in lexer.take_diagnostics() {
                for label in &mut diagnostic.labels {
                    label.span = self.adjust(label.span);
                }
                self.diagnostics.push(diagnostic);
            }
            // Every token and directive stays within this physical window.
            // Publish the window before delivering any of its tokens.
            self.map.write().map_err(|_| "source map lock poisoned")?
                .append_stream_window(self.file, self.offset, Arc::from(text.as_ref()))?;
            for token in &mut tokens { token.span = self.adjust(token.span); }
            self.offset = end;
            self.pending = tokens.into();
            return Ok(());
        }
    }
}

impl<R: BufRead> Iterator for SourceReader<R> {
    type Item = PpToken;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(token) = self.pending.pop_front() { return Some(token); }
            if self.eof || self.error.is_some() { return None; }
            if let Err(error) = self.fill() { self.error = Some(error); return None; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;

    #[test]
    fn split_windows_match_contiguous_lexer() {
        let bytes = b"#define JOIN a??/\r\nb\n/* multiline\ncomment */ #define VALUE 42\nconst char *s=\"\xc3\xa9\xff\";\nJOIN VALUE\n";
        let text = crate::source_charset::decode_source_bytes(bytes);
        let map = Arc::new(RwLock::new(SourceMap::new()));
        let id = map.write().unwrap().add_stream_file(PathBuf::from("test.c"));
        let mut reader = SourceReader::new(Cursor::new(bytes), map.clone(), id);
        reader.target = 8;
        let actual: Vec<_> = reader.by_ref().collect();
        assert!(reader.take_error().is_none());
        assert!(reader.take_diagnostics().is_empty());
        assert_eq!(actual, Tokenizer::new(id, &text).collect::<Vec<_>>());
        let map = map.read().unwrap();
        for token in actual {
            let lo = token.span.lo.0 as usize;
            let hi = token.span.hi.0 as usize;
            assert_eq!(map.file(id).source_slice(lo..hi), Some(&text[lo..hi]));
        }
    }
}
