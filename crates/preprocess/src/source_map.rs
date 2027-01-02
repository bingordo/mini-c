//! Maps output lines from external C preprocessors back to original files.
//! Columns are intentionally not reconstructed across macro expansion.
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub file: String,
    pub line: usize,
}

#[derive(Debug)]
pub struct SourceMap {
    line_starts: Vec<usize>,
    runs: Vec<OriginRun>,
    files: Vec<Arc<str>>,
    origins: Vec<OnceLock<Box<Origin>>>,
    #[cfg(test)]
    build_filename_allocations: usize,
    #[cfg(test)]
    build_filename_bytes: usize,
    #[cfg(test)]
    lazy_filename_allocations: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    lazy_filename_bytes: std::sync::atomic::AtomicUsize,
}

impl Clone for SourceMap {
    fn clone(&self) -> Self {
        Self {
            line_starts: self.line_starts.clone(),
            runs: self.runs.clone(),
            files: self.files.clone(),
            origins: (0..self.origins.len()).map(|_| OnceLock::new()).collect(),
            #[cfg(test)]
            build_filename_allocations: self.build_filename_allocations,
            #[cfg(test)]
            build_filename_bytes: self.build_filename_bytes,
            #[cfg(test)]
            lazy_filename_allocations: std::sync::atomic::AtomicUsize::new(
                self.lazy_filename_allocations.load(std::sync::atomic::Ordering::Relaxed),
            ),
            #[cfg(test)]
            lazy_filename_bytes: std::sync::atomic::AtomicUsize::new(
                self.lazy_filename_bytes.load(std::sync::atomic::Ordering::Relaxed),
            ),
        }
    }
}

#[derive(Debug, Clone)]
struct OriginRun {
    /// First output line index described by this run.
    output_line: usize,
    /// Index into [`SourceMap::files`].
    file: usize,
    /// Logical line number at `output_line` for ordinary runs, or the next
    /// logical line for marker runs.
    line_start: usize,
    /// A `#line`/`# N` marker line itself maps to line zero.
    marker: bool,
}

#[derive(Default)]
struct FileInterner {
    names: Vec<Arc<str>>,
    ids: HashMap<Arc<str>, usize>,
    allocations: usize,
    bytes: usize,
}

impl FileInterner {
    fn intern(&mut self, name: &str) -> usize {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        let shared: Arc<str> = Arc::from(name);
        let id = self.names.len();
        self.allocations += 1;
        self.bytes += name.len();
        self.names.push(shared.clone());
        self.ids.insert(shared, id);
        id
    }
}

fn push_ordinary_run(runs: &mut Vec<OriginRun>, file: usize, line: usize, output_line: usize) {
    if let Some(last) = runs.last() {
        if !last.marker && last.file == file {
            // Consecutive ordinary lines in one file advance by one logical
            // line each, so the existing run describes them without another
            // entry or filename copy.
            return;
        }
    }
    runs.push(OriginRun { output_line, file, line_start: line, marker: false });
}

impl SourceMap {
    pub fn from_preprocessed(source: &str, default_file: &str) -> Self {
        let mut interner = FileInterner::default();
        let mut current_file = interner.intern(default_file);
        let mut runs = Vec::new();
        let mut line_starts = Vec::new();
        let mut line = 1usize;
        let mut offset = 0;
        for segment in source.split_inclusive('\n') {
            let output_line = line_starts.len();
            line_starts.push(offset);
            if let Some((new_line, new_file)) = parse_marker_borrowed(segment) {
                if let Some(new_file) = new_file {
                    current_file = interner.intern(new_file.as_ref());
                }
                line = new_line;
                runs.push(OriginRun {
                    output_line,
                    file: current_file,
                    line_start: line,
                    marker: true,
                });
            } else {
                push_ordinary_run(&mut runs, current_file, line, output_line);
                line = line.saturating_add(1);
            }
            offset += segment.len();
        }
        if source.is_empty() || source.ends_with('\n') {
            let output_line = line_starts.len();
            line_starts.push(offset);
            push_ordinary_run(&mut runs, current_file, line, output_line);
        }
        let origins = (0..line_starts.len()).map(|_| OnceLock::new()).collect();
        Self {
            line_starts,
            runs,
            files: interner.names,
            origins,
            #[cfg(test)]
            build_filename_allocations: interner.allocations,
            #[cfg(test)]
            build_filename_bytes: interner.bytes,
            #[cfg(test)]
            lazy_filename_allocations: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            lazy_filename_bytes: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Resolve a byte offset to the original file and line. No original column is claimed.
    pub fn origin(&self, byte_offset: usize) -> &Origin {
        let index = self
            .line_starts
            .partition_point(|&start| start <= byte_offset)
            .saturating_sub(1);
        self.origins[index]
            .get_or_init(|| {
                let run_index = self
                    .runs
                    .partition_point(|run| run.output_line <= index)
                    .saturating_sub(1);
                let run = &self.runs[run_index];
                let line = if run.marker {
                    0
                } else {
                    run.line_start.saturating_add(index - run.output_line)
                };
                let file = &self.files[run.file];
                #[cfg(test)]
                {
                    self.lazy_filename_allocations
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.lazy_filename_bytes
                        .fetch_add(file.len(), std::sync::atomic::Ordering::Relaxed);
                }
                Box::new(Origin { file: file.to_string(), line })
            })
            .as_ref()
    }
}

fn parse_marker_borrowed(segment: &str) -> Option<(usize, Option<Cow<'_, str>>)> {
    let mut s = segment.trim_start().strip_prefix('#')?.trim_start();
    let explicit = s.starts_with("line");
    if let Some(rest) = s.strip_prefix("line") {
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        s = rest.trim_start();
    }
    let digit_count = s.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 {
        return None;
    }
    let line: usize = s[..digit_count].parse().ok()?;
    s = s[digit_count..].trim_start();
    if explicit && s.is_empty() {
        return Some((line, None));
    }
    let rest = s.strip_prefix('"')?;
    let mut chars = rest.char_indices();
    let mut escaped = false;
    let closing = loop {
        let (index, ch) = chars.next()?;
        match ch {
            '"' => break index,
            '\n' | '\r' => return None,
            '\\' => {
                escaped = true;
                chars.next()?;
            }
            _ => {}
        }
    };
    let raw = &rest[..closing];
    if !escaped {
        return Some((line, Some(Cow::Borrowed(raw))));
    }
    let mut file = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next()? {
                '"' => file.push('"'),
                '\\' => file.push('\\'),
                'n' => file.push('\n'),
                'r' => file.push('\r'),
                other => {
                    file.push('\\');
                    file.push(other);
                }
            },
            ch => file.push(ch),
        }
    }
    Some((line, Some(Cow::Owned(file))))
}

/// Recognizes both '# 42 "file" flags' and '#line 42 "file"' directives.
/// Other directives remain ordinary lines; filenames may contain spaces.
pub(crate) fn parse_marker(segment: &str) -> Option<(usize, Option<String>)> {
    parse_marker_borrowed(segment)
        .map(|(line, file)| (line, file.map(Cow::into_owned)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gcc_and_line_markers() {
        let src = "# 1 \"a.c\"\nint x;\n# 8 \"header with spaces.h\" 1\nint y;\n#line 20 \"a.c\"\nint z;\n";
        let map = SourceMap::from_preprocessed(src, "unknown");
        assert_eq!(
            map.origin(src.find("int x").unwrap()),
            &Origin {
                file: "a.c".into(),
                line: 1
            }
        );
        assert_eq!(
            map.origin(src.find("int y").unwrap()),
            &Origin {
                file: "header with spaces.h".into(),
                line: 8
            }
        );
        assert_eq!(
            map.origin(src.find("int z").unwrap()),
            &Origin {
                file: "a.c".into(),
                line: 20
            }
        );
    }
    #[test]
    fn escaped_marker_paths_and_line_directives() {
        let src = "# 5 \"dir/with \\\"quotes\\\" and \\\\slash.h\" 1\nint from_header;\n#line 70 \"main file.c\"\nint from_source;\n";
        let map = SourceMap::from_preprocessed(src, "fallback.c");
        assert_eq!(
            map.origin(src.find("int from_header").unwrap()),
            &Origin { file: "dir/with \"quotes\" and \\slash.h".into(), line: 5 },
        );
        assert_eq!(
            map.origin(src.find("int from_source").unwrap()),
            &Origin { file: "main file.c".into(), line: 70 },
        );
        // The diagnostic for a token *at* the end of a physical line
        // belongs to the next line, not the previous declaration.
        assert_eq!(map.origin(src.len()), &Origin {
            file: "main file.c".into(), line: 71,
        });
    }

    #[test]
    fn malformed_markers_do_not_redirect_diagnostics() {
        let src = "#line1 \"fake.c\"\nint a;\n# 3 \"unterminated\nint b;\n";
        let map = SourceMap::from_preprocessed(src, "original.c");
        assert_eq!(map.origin(src.find("int a").unwrap()).file, "original.c");
        assert_eq!(map.origin(src.find("int b").unwrap()).file, "original.c");
        assert_eq!(map.origin(src.find("int b").unwrap()).line, 4);
    }

    #[test]
    fn empty_source_and_no_markers() {
        let map = SourceMap::from_preprocessed("", "empty.c");
        assert_eq!(
            map.origin(0),
            &Origin {
                file: "empty.c".into(),
                line: 1
            }
        );
        let map = SourceMap::from_preprocessed("int a;\nint b;", "raw.c");
        assert_eq!(
            map.origin(7),
            &Origin {
                file: "raw.c".into(),
                line: 2
            }
        );
    }

    #[test]
    fn one_filename_is_interned_for_dense_and_marker_heavy_input() {
        const LINES: usize = 10_000;
        let filename = "a".repeat(100);
        let dense = "int x;\n".repeat(LINES);
        let map = SourceMap::from_preprocessed(&dense, &filename);
        assert_eq!(map.files.len(), 1);
        assert_eq!(map.runs.len(), 1);
        assert_eq!(map.line_starts.len(), LINES + 1);
        assert_eq!(map.build_filename_allocations, 1);
        assert_eq!(map.build_filename_bytes, filename.len());
        assert!(map.origins.iter().all(|slot| slot.get().is_none()));
        assert_eq!(
            map.lazy_filename_allocations.load(std::sync::atomic::Ordering::Relaxed),
            0,
        );
        let origin = map.origin(dense.rfind("int x;").unwrap());
        assert_eq!(origin.file, filename);
        assert_eq!(origin.line, LINES);
        assert_eq!(
            map.lazy_filename_allocations.load(std::sync::atomic::Ordering::Relaxed),
            1,
        );
        assert_eq!(
            map.lazy_filename_bytes.load(std::sync::atomic::Ordering::Relaxed),
            filename.len(),
        );

        let mut markers = String::new();
        for i in 0..LINES {
            markers.push_str(&format!("# {} \"{}\" 1\nint x;\n", i + 1, if i % 2 == 0 { "header-a.h" } else { "header-b.h" }));
        }
        let map = SourceMap::from_preprocessed(&markers, &filename);
        assert_eq!(map.files.len(), 3, "default plus two interned marker names");
        assert_eq!(map.build_filename_allocations, 3);
        assert_eq!(
            map.build_filename_bytes,
            filename.len() + "header-a.h".len() + "header-b.h".len(),
        );
        assert_eq!(map.runs.len(), LINES * 2);
        let origin = map.origin(0);
        assert_eq!(origin.line, 0);
        assert_eq!(origin.file, "header-a.h");
        assert_eq!(
            map.lazy_filename_allocations.load(std::sync::atomic::Ordering::Relaxed),
            1,
        );
        assert_eq!(
            map.lazy_filename_bytes.load(std::sync::atomic::Ordering::Relaxed),
            "header-a.h".len(),
        );

        let eof_src = String::from("#line 9 \"end.h\"\n");
        let map = SourceMap::from_preprocessed(&eof_src, "fallback.c");
        assert_eq!(map.origin(0).line, 0);
        assert_eq!(map.origin(eof_src.len()), &Origin { file: "end.h".into(), line: 9 });
    }
}
