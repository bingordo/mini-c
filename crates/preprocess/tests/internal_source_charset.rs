//! GCC-compatible source character-set handling in the internal CPP (#10642).
//!
//! GCC's default UTF-8 input charset passes bytes through untouched inside
//! comments and literals and rejects them only where a token must start.
//! The internal preprocessor must accept the same inputs, preserve the
//! original bytes (no lossy replacement), and keep line locations.
#![cfg(feature = "internal-rcc")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mini_c_preprocess::{file, Config};
use mini_c_syntax::source_charset::{decode_source_bytes, encode_source_text};

static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    dir: PathBuf,
    root: PathBuf,
}

impl Fixture {
    /// Write a root source given as raw bytes plus any included headers.
    fn new(root_bytes: &[u8], headers: &[(&str, &[u8])]) -> Self {
        let name = format!(
            "mini-c-charset-{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
            NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("sample.c");
        std::fs::write(&root, root_bytes).unwrap();
        for (name, bytes) in headers {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        Self { dir, root }
    }

    fn args(&self) -> Vec<OsString> {
        vec![
            OsString::from("-E"),
            OsString::from(format!("-I{}", self.dir.display())),
        ]
    }

    fn internal(&self) -> Result<String, mini_c_preprocess::Error> {
        file(&self.root, &Config {
            executable: OsString::from("internal"),
            args: self.args(),
        })
    }

    fn external(&self) -> Result<String, mini_c_preprocess::Error> {
        file(&self.root, &Config {
            executable: OsString::from("cc"),
            args: self.args(),
        })
    }

    /// Collect the streaming internal CPP token spellings.
    fn stream_spellings(&self) -> Result<Vec<String>, String> {
        let stream = mini_c_preprocess::internal_rcc::stream::start(
            &self.root, &self.args(),
        )?;
        let mut spellings = Vec::new();
        for next in stream {
            spellings.push(next?.spelling.to_string());
        }
        Ok(spellings)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The LLVM SingleSource Misc/fbench.c pattern: a legacy Latin-1 byte
/// (0xB2, "Indigo²") inside the leading benchmark-result block comment.
const LEGACY_COMMENT: &[u8] = b"/*\n  0.0883  0.2166  Silicon Graphics Indigo\xb2, MIPS R4400,\n                        175 Mhz, \"-O3\".\n*/\nint main(void) { return 0; }\n";

#[test]
fn valid_utf8_is_unchanged() {
    let fixture = Fixture::new(
        "/* caf\u{e9} — unicode comment */\nconst char *s = \"x\";\nint main(void) { return 0; }\n"
            .as_bytes(),
        &[],
    );
    let internal = fixture.internal().unwrap();
    // No escape characters appear and the text round-trips byte-exactly.
    assert!(!internal.contains('\u{e000}'));
    assert_eq!(encode_source_text(&internal), internal.as_bytes());
    // Streaming delivery sees the same acceptance.
    assert!(fixture.stream_spellings().is_ok());
}

#[test]
fn legacy_byte_in_block_comment_is_accepted() {
    let fixture = Fixture::new(LEGACY_COMMENT, &[]);
    let internal = fixture.internal().unwrap();
    // The comment is discarded; the surviving text is plain ASCII.
    assert!(internal.contains("int main"));
    assert!(!internal.contains('\u{e0b2}'));
    assert!(fixture.stream_spellings().is_ok());
}

#[test]
fn legacy_byte_in_line_comment_is_accepted() {
    let fixture = Fixture::new(b"int x; // Indigo\xb2\nint main(void) { return x; }\n", &[]);
    assert!(fixture.internal().is_ok());
    assert!(fixture.stream_spellings().is_ok());
}

#[test]
fn legacy_byte_in_string_literal_keeps_its_exact_byte() {
    let fixture = Fixture::new(b"const char *s = \"Indigo\xb2\";\n", &[]);
    let internal = fixture.internal().unwrap();
    // The literal spelling carries a private-use escape, not a lossy
    // replacement character, and re-encodes to the original byte stream.
    assert!(internal.contains('\u{e0b2}'));
    assert!(!internal.contains('\u{fffd}'));
    let bytes = encode_source_text(&internal);
    assert!(bytes.windows(b"\"Indigo\xb2\"".len()).any(|w| w == b"\"Indigo\xb2\""));
    // The syntax crate's literal decoder recovers the original byte.
    let spelling = fixture.stream_spellings().unwrap()
        .into_iter()
        .find(|s| s.starts_with('"'))
        .expect("string literal token");
    assert_eq!(
        mini_c_syntax::string_literal::decode_narrow_string(&spelling),
        Ok(b"Indigo\xb2\0".to_vec()),
    );
}

#[test]
fn legacy_byte_in_character_constant_keeps_its_value() {
    let fixture = Fixture::new(b"int c = '\\x42';\nint d = '\xb2';\n", &[]);
    let spellings = fixture.stream_spellings().unwrap();
    let constant = spellings.iter()
        .find(|s| s.contains('\u{e0b2}'))
        .expect("character constant token with the legacy byte");
    assert_eq!(
        mini_c_syntax::char_literal::parse_ascii_character(constant),
        Ok(0xB2),
    );
}

/// A legacy byte where a token must start must still be rejected.
/// The CPP now reports this error directly rather than deferring it to the
/// syntax lexer; both materialized and streaming paths must retain it.
#[test]
fn legacy_byte_in_identifier_position_is_still_rejected() {
    let fixture = Fixture::new(b"int ok;\nint bad\xb2name;\n", &[]);
    let error = fixture.internal().unwrap_err().to_string();
    assert!(error.contains("error[E0001]") && error.contains(":2:8:"), "{error}");
    let stream = fixture.stream_spellings().unwrap_err();
    assert!(stream.contains("error[E0001]") && stream.contains(":2:8:"), "{stream}");
    // Source decoding still preserves the original bytes.
    let decoded = decode_source_bytes(b"int bad\xb2name;");
    assert_eq!(encode_source_text(&decoded), b"int bad\xb2name;".to_vec());
    // Genuine non-ASCII identifiers are still rejected by Mini-C's parser.
    let unicode = Fixture::new("int ok;\nint bad\u{e9}name;\n".as_bytes(), &[]);
    match unicode.internal() {
        Ok(output) => assert!(mini_c_syntax::lexer::scan(&output).is_err()),
        Err(error) => assert!(error.to_string().contains("error[E0001]"), "{error}"),
    }
}

#[test]
fn legacy_byte_in_included_header_comment_is_accepted() {
    let fixture = Fixture::new(
        b"#include \"legacy.h\"\nint main(void) { return LEGACY_VALUE; }\n",
        &[("legacy.h", b"/* header Indigo\xb2 */\n#define LEGACY_VALUE 7\n")],
    );
    let internal = fixture.internal().unwrap();
    assert!(internal.contains("7"));
    assert!(fixture.stream_spellings().is_ok());
}

#[test]
fn invalid_and_truncated_sequences_round_trip_exactly() {
    // Lone continuation bytes, an overlong form and a sequence truncated at
    // EOF inside a line comment: accepted, and every original byte recoverable.
    for body in [
        &b"/* lone \xb2 byte */\nint x;\n"[..],
        &b"/* overlong \xc0\xaf */\nint x;\n"[..],
        &b"// truncated \xe2\x82"[..],
        &b"// eof comment with \xf0\x90\x28 tail\nint x;\n"[..],
    ] {
        let fixture = Fixture::new(body, &[]);
        assert!(fixture.internal().is_ok(), "{body:?}");
        let decoded = decode_source_bytes(body);
        assert_eq!(encode_source_text(&decoded), body.to_vec());
    }
}

#[test]
fn unterminated_block_comment_with_truncated_bytes_is_rejected() {
    let body = b"/* truncated \xe2\x82";
    let fixture = Fixture::new(body, &[]);
    let error = fixture.internal().unwrap_err().to_string();
    assert!(error.contains("error[E0004]"), "{error}");
    assert_eq!(encode_source_text(&decode_source_bytes(body)), body.to_vec());
}

#[test]
fn external_cpp_parity_for_legacy_comment_and_literal() {
    // GCC accepts the same inputs; where the host cc is unavailable the
    // parity check skips, matching the differential suite's convention.
    let tokens = |text: &str| -> Vec<String> {
        mini_c_syntax::lexer::scan(text).expect("valid preprocessed tokens")
            .iter().map(|token| token.text.to_string()).collect()
    };
    let fixture = Fixture::new(LEGACY_COMMENT, &[]);
    let external = match fixture.external() {
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => return,
        other => other.unwrap(),
    };
    let internal = fixture.internal().unwrap();
    assert_eq!(tokens(&internal), tokens(&external));

    // A legacy byte inside a literal survives GCC -E as a raw byte; both
    // paths must deliver the same tokens and re-encode to the same bytes.
    let literal = Fixture::new(b"const char *s = \"a\xb2b\";\n", &[]);
    let external = match literal.external() {
        Err(mini_c_preprocess::Error::Io(e))
            if e.kind() == std::io::ErrorKind::NotFound => return,
        other => other.unwrap(),
    };
    let internal = literal.internal().unwrap();
    assert_eq!(tokens(&internal), tokens(&external));
    for output in [&internal, &external] {
        let bytes = encode_source_text(output);
        assert!(
            bytes.windows(b"\"a\xb2b\"".len()).any(|w| w == b"\"a\xb2b\""),
            "raw legacy byte preserved: {bytes:?}",
        );
    }
}

#[test]
fn line_locations_survive_legacy_bytes() {
    // Newlines are ASCII and never escaped: the diagnostic for the bad
    // identifier must retain its physical line after a legacy-byte comment.
    let fixture = Fixture::new(
        b"/* comment \xb2 spanning\n   two lines */\nint a;\nint b\xb2ad;\n",
        &[],
    );
    let error = fixture.internal().unwrap_err().to_string();
    assert!(error.contains(":4:6:") && error.contains("error[E0001]"), "{error}");
    let error = fixture.stream_spellings().unwrap_err();
    assert!(error.contains(":4:6:") && error.contains("error[E0001]"), "{error}");
}

#[test]
fn upstream_fbench_pattern_replays() {
    // Minimized replay of LLVM SingleSource Misc/fbench.c and ffbench.c:
    // unmodified benchmark-result tables with Latin-1 0xB2 in the leading
    // block comment, followed by real code.
    let fbench_like = Fixture::new(LEGACY_COMMENT, &[]);
    assert!(fbench_like.internal().is_ok());
    assert!(fbench_like.stream_spellings().is_ok());

    let ffbench_like = Fixture::new(
        b"/*\n\t      34.9\t  Silicon Graphics Indigo\xb2, MIPS R4400,\n\t                          175 Mhz, IRIX 5.2, \"-O\".\n\t      17.25\t  Silicon Graphics Indigo\xb2, MIPS R4400,\n*/\nstatic void fourn(double *data) { data[0] = 1.0; }\n",
        &[],
    );
    assert!(ffbench_like.internal().is_ok());
    assert!(ffbench_like.stream_spellings().is_ok());
}

#[test]
fn fixture_paths_are_absolute() {
    // Guard for the helpers above: diagnostics must name the root file.
    let fixture = Fixture::new(b"int x;\n", &[]);
    assert!(Path::new(&fixture.root).is_absolute());
    assert!(fixture.internal().is_ok());
}
