//! GCC-compatible source character-set decoding for C translation inputs.
//!
//! GCC's default input character set is UTF-8, but libcpp only *decodes*
//! bytes where the C grammar needs character values: identifiers and
//! universal character names. Bytes inside comments and string/character
//! literals pass through to the execution character set untouched, so a
//! legacy-encoded byte such as `0xB2` (Latin-1 `²`) is accepted in a
//! comment or literal and rejected only when it appears where a token
//! must start ("stray '\262' in program").
//!
//! The Mini-C pipeline stores source text as `str`, so raw non-UTF-8
//! bytes cannot be kept verbatim. This module decodes source bytes with
//! the same acceptance policy while keeping every byte recoverable:
//!
//! - Valid UTF-8 sequences decode strictly, exactly as before.
//! - Each byte that is not part of a valid UTF-8 sequence maps to the
//!   private-use code point `U+E000 + byte` (only `U+E080..=U+E0FF` can
//!   occur, since ASCII bytes always decode). The mapping is a bijection
//!   onto those code points, so [`encode_source_text`] restores the
//!   original byte stream exactly and literal decoders can recover the
//!   original byte with [`escaped_source_byte`].
//!
//! This is the Rust analogue of Python's `surrogateescape` error handler
//! (Rust `char` cannot hold the surrogate code points Python uses).
//! Newlines are ASCII and therefore always decode unchanged, so line
//! numbers and `#line` semantics are preserved. Byte columns after an
//! escaped byte on the same line shift by the escape's UTF-8 width;
//! line locations never move.
//!
//! Genuine private-use characters in `U+E080..=U+E0FF` are
//! indistinguishable from escaped bytes; like `surrogateescape`, this
//! module accepts that ambiguity rather than silently dropping data.

use std::borrow::Cow;

/// Private-use base added to an undecodable source byte.
pub const ESCAPE_BASE: u32 = 0xE000;

/// Map one undecodable source byte to its private-use escape character.
///
/// Only bytes `0x80..=0xFF` can be undecodable (ASCII is always valid
/// UTF-8), so the result always lies in `U+E080..=U+E0FF`.
pub fn escape_byte(byte: u8) -> char {
    char::from_u32(ESCAPE_BASE + u32::from(byte))
        .expect("private-use escape base plus byte is a valid char")
}

/// Recover the original source byte for an escape character produced by
/// [`escape_byte`]. Returns `None` for any other character, including
/// genuine non-ASCII text, so literal decoders keep rejecting text that
/// was never a raw source byte.
pub fn escaped_source_byte(c: char) -> Option<u8> {
    let code = c as u32;
    if (ESCAPE_BASE + 0x80..=ESCAPE_BASE + 0xFF).contains(&code) {
        Some((code - ESCAPE_BASE) as u8)
    } else {
        None
    }
}

/// Decode source bytes the way GCC's default UTF-8 input charset accepts
/// them: valid UTF-8 passes through unchanged and every other byte is
/// preserved as a private-use escape character (see the module docs).
///
/// The decode is a single pass over the input and never fails; bytes that
/// appear where a C token must start are diagnosed later by the lexer as
/// stray characters, matching GCC. Borrows the input when it is already
/// valid UTF-8 so unchanged sources cost no copy.
pub fn decode_source_bytes(bytes: &[u8]) -> Cow<'_, str> {
    let mut error = match std::str::from_utf8(bytes) {
        Ok(text) => return Cow::Borrowed(text),
        Err(error) => error,
    };
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        let valid = error.valid_up_to();
        // `valid_up_to` guarantees this prefix is well-formed UTF-8.
        text.push_str(
            std::str::from_utf8(&rest[..valid]).expect("valid_up_to prefix must be UTF-8"),
        );
        rest = &rest[valid..];
        match error.error_len() {
            // Escape each byte of the invalid sequence individually so the
            // original bytes round-trip exactly through `encode_source_text`.
            Some(len) => {
                for &byte in &rest[..len] {
                    text.push(escape_byte(byte));
                }
                rest = &rest[len..];
            }
            // A truncated sequence at end of input: escape every remaining
            // byte; none of them can begin a valid sequence anymore.
            None => {
                for &byte in rest {
                    text.push(escape_byte(byte));
                }
                rest = &[];
            }
        }
        if rest.is_empty() {
            break;
        }
        match std::str::from_utf8(rest) {
            Ok(tail) => {
                text.push_str(tail);
                break;
            }
            Err(next) => error = next,
        }
    }
    Cow::Owned(text)
}

/// Restore the exact original byte stream for text produced by
/// [`decode_source_bytes`]: escape characters map back to their source
/// byte and everything else re-encodes as UTF-8.
pub fn encode_source_text(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        match escaped_source_byte(c) {
            Some(byte) => bytes.push(byte),
            None => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_utf8_passes_through_unchanged() {
        for text in [
            "",
            "int main(void) { return 0; }\n",
            "/* caf\u{e9} — unicode comment */\nconst char *s = \"caf\u{e9}\";\n",
            "\u{0}\u{7f}",
        ] {
            assert_eq!(decode_source_bytes(text.as_bytes()).as_ref(), text);
            assert_eq!(encode_source_text(text), text.as_bytes());
        }
    }

    #[test]
    fn every_byte_value_round_trips() {
        let all: Vec<u8> = (0u8..=255).collect();
        let decoded = decode_source_bytes(&all);
        assert_eq!(encode_source_text(&decoded), all);
    }

    #[test]
    fn legacy_bytes_escape_and_round_trip() {
        // Latin-1 "Indigo\xb2" as in LLVM SingleSource Misc/fbench.c.
        let source = b"/* Silicon Graphics Indigo\xb2, MIPS R4400 */\nint x;\n";
        let decoded = decode_source_bytes(source);
        assert!(decoded.contains('\u{e0b2}'));
        assert_eq!(encode_source_text(&decoded), source.to_vec());
        // Line structure is preserved for diagnostics and #line markers.
        assert_eq!(decoded.matches('\n').count(), 2);
    }

    #[test]
    fn invalid_sequences_escape_per_byte() {
        // Lone continuation byte, overlong form, truncated sequence at EOF.
        for source in [
            &b"\xb2"[..],
            &b"\xc0\xaf"[..],
            &b"\xe2\x82"[..],
            &b"a\xf0\x90\x28b"[..],
            &b"\xed\xa0\x80"[..],
        ] {
            let decoded = decode_source_bytes(source);
            assert_eq!(encode_source_text(&decoded), source.to_vec());
            assert!(!decoded.is_empty());
        }
    }

    #[test]
    fn valid_sequences_after_errors_stay_decoded() {
        // An invalid byte must not mojibake following valid UTF-8.
        let source = b"\xb2 caf\xc3\xa9\n";
        let decoded = decode_source_bytes(source);
        assert!(decoded.contains("caf\u{e9}"));
        assert_eq!(encode_source_text(&decoded), source.to_vec());
    }

    #[test]
    fn escape_inverse_rejects_genuine_text() {
        assert_eq!(escaped_source_byte('\u{e0b2}'), Some(0xB2));
        assert_eq!(escaped_source_byte('\u{e07f}'), None);
        assert_eq!(escaped_source_byte('\u{e100}'), None);
        assert_eq!(escaped_source_byte('\u{e9}'), None);
        assert_eq!(escaped_source_byte('A'), None);
    }
}
