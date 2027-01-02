//! Preprocessing source positions, sparse source map, and symbol interner.

mod file;
mod pos;
mod source_map;
mod symbol;

pub use file::{FileId, SourceFile};
pub use pos::{BytePos, Span, DUMMY_SP};
pub use source_map::{LineCol, SourceMap};
pub use symbol::{Interner, Symbol};

