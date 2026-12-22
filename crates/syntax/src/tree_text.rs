//! Streaming indentation-based AST text. No intermediate tree is built.
use std::io::{self, Write};

pub struct TreeWriter<W> {
    out: W,
    depth: usize,
}

impl<W: Write> TreeWriter<W> {
    pub fn new(out: W) -> Self { Self { out, depth: 0 } }

    pub fn line(&mut self, text: std::fmt::Arguments<'_>) -> io::Result<()> {
        for _ in 0..self.depth { self.out.write_all(b"  ")?; }
        self.out.write_fmt(text)?;
        self.out.write_all(b"\n")
    }

    pub fn children(&mut self, f: impl FnOnce(&mut Self) -> io::Result<()>) -> io::Result<()> {
        self.depth += 1;
        let result = f(self);
        self.depth -= 1;
        result
    }
}

/// Quoted string escaping is explicit and independent of Rust Debug output.
pub struct Quoted<'a>(pub &'a str);
impl std::fmt::Display for Quoted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("\"")?;
        for ch in self.0.chars() {
            match ch {
                '"' => f.write_str("\\\"")?,
                '\\' => f.write_str("\\\\")?,
                '\n' => f.write_str("\\n")?,
                '\r' => f.write_str("\\r")?,
                '\t' => f.write_str("\\t")?,
                ch if ch.is_control() => write!(f, "\\u{{{:x}}}", ch as u32)?,
                ch => write!(f, "{ch}")?,
            }
        }
        f.write_str("\"")
    }
}
