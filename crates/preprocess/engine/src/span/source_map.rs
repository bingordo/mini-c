//! Source map: registry of source files + position → (file, line, col) lookup.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mini_c_syntax::source::physical_line_index;

use crate::span::file::{FileId, SourceFile};
use crate::span::pos::BytePos;

/// 1-based (line, column) pair. Column is a byte offset within the line.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct LineCol {
    /// 1-based line number.
    pub line: u32,
    /// 1-based column (bytes from start of line + 1).
    pub col: u32,
}

/// Collection of all `SourceFile`s loaded during a compilation.
#[derive(Debug, Default)]
pub struct SourceMap {
    files: Vec<SourceFile>,
}

impl SourceMap {
    /// Create an empty source map.
    pub fn new() -> Self {
        Self { files: Vec::new() }
    }

    /// Register a new in-memory source file and return its id.
    pub fn add_file(&mut self, name: PathBuf, src: Arc<str>) -> FileId {
        let id = FileId(self.files.len() as u32);
        self.files.push(SourceFile::new(id, name, src));
        id
    }

    /// Register a physical file whose text will arrive in lexical windows.
    pub fn add_stream_file(&mut self, name: PathBuf) -> FileId {
        let id = FileId(self.files.len() as u32);
        self.files.push(SourceFile::new_stream(id, name));
        id
    }

    /// Register the next complete source window with its physical base.
    pub fn append_stream_window(&mut self, file: FileId, base: usize, text: Arc<str>) -> Result<(), &'static str> {
        self.files[file.0 as usize].append_window(base, text)
    }

    /// Drop completed source windows unless they contain live macro or
    /// expansion spans. Consumers holding source-origin Arcs remain valid.
    pub fn retire_stream_windows(&mut self, file: FileId, consumed: usize, live: &[(usize, usize)]) {
        self.files[file.0 as usize].retire_windows(consumed, live);
    }

    /// Load a file from disk.
    pub fn load_file(&mut self, path: &Path) -> std::io::Result<FileId> {
        let bytes = std::fs::read(path)?;
        let src: Arc<str> = Arc::from(mini_c_syntax::source_charset::decode_source_bytes(&bytes));
        Ok(self.add_file(path.to_path_buf(), src))
    }

    /// Look up a source file by id.
    pub fn file(&self, id: FileId) -> &SourceFile {
        &self.files[id.0 as usize]
    }

    /// Reclaim source text at an explicitly opted-in streaming boundary.
    /// The consumer must enumerate all still-live source spans.
    pub fn compact_file(&mut self, id: FileId, spans: &[(usize, usize)]) {
        self.files[id.0 as usize].compact(spans);
    }

    /// Iterate every registered source file.
    pub fn files(&self) -> impl Iterator<Item = &SourceFile> {
        self.files.iter()
    }

    /// Resolve a byte position to a 1-based (line, column) pair.
    pub fn lookup_line_col(&self, file: FileId, pos: BytePos) -> LineCol {
        let f = self.file(file);
        let p = pos.0;
        let line_idx = physical_line_index(&f.line_starts, p);
        let line_start = f.line_starts[line_idx];
        LineCol { line: (line_idx as u32) + 1, col: p - line_start + 1 }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_load_uses_same_lossless_charset_as_streaming() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("mixed.c");
        let bytes = b"/* \xb2 caf\xc3\xa9 */\r\nint x;\n";
        std::fs::write(&path, bytes).unwrap();
        let mut map = SourceMap::new();
        let id = map.load_file(&path).unwrap();
        let file = map.file(id);
        assert_eq!(file.src.as_ref(), mini_c_syntax::source_charset::decode_source_bytes(bytes).as_ref());
        assert_eq!(mini_c_syntax::source_charset::encode_source_text(&file.src).as_slice(), bytes.as_slice());
        assert_eq!(map.lookup_line_col(id, BytePos(file.line_starts[1])), LineCol { line: 2, col: 1 });
    }
}
