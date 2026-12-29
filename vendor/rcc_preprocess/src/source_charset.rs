//! Byte-preserving source decode for included files.
//!
//! Mirror of `mini-c-syntax::source_charset` (see that module for the full
//! rationale): GCC's default UTF-8 input charset passes bytes through
//! untouched inside comments and literals, so this vendored crate decodes
//! include sources with the same private-use escape policy instead of
//! rejecting non-UTF-8 headers. The copy exists here because the vendored
//! rcc crates deliberately do not depend on Mini-C crates; keep the two in
//! sync when either changes. Escape characters are resolved back to their
//! original bytes by the Mini-C syntax crate's literal decoders.

use std::borrow::Cow;

/// Private-use base added to an undecodable source byte; mirrors
/// `mini_c_syntax::source_charset::ESCAPE_BASE`.
const ESCAPE_BASE: u32 = 0xE000;

/// Map one undecodable source byte to its private-use escape character.
fn escape_byte(byte: u8) -> char {
    char::from_u32(ESCAPE_BASE + u32::from(byte))
        .expect("private-use escape base plus byte is a valid char")
}

/// Decode source bytes the way GCC's default UTF-8 input charset accepts
/// them: valid UTF-8 passes through unchanged and every other byte is
/// preserved as a private-use escape character. Single pass, never fails;
/// bytes in token position are diagnosed later by the lexer.
pub fn decode_source_bytes(bytes: &[u8]) -> Cow<'_, str> {
    let mut error = match std::str::from_utf8(bytes) {
        Ok(text) => return Cow::Borrowed(text),
        Err(error) => error,
    };
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        let valid = error.valid_up_to();
        text.push_str(
            std::str::from_utf8(&rest[..valid]).expect("valid_up_to prefix must be UTF-8"),
        );
        rest = &rest[valid..];
        match error.error_len() {
            Some(len) => {
                for &byte in &rest[..len] {
                    text.push(escape_byte(byte));
                }
                rest = &rest[len..];
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_syntax_crate_mapping() {
        // Same escape code points as mini-c-syntax::source_charset so the
        // syntax crate's literal decoders recover the original bytes.
        let source = b"/* Indigo\xb2 */\nconst char *s = \"x\xb2y\";\n";
        let decoded = decode_source_bytes(source);
        assert!(decoded.contains('\u{e0b2}'));
        assert_eq!(decoded.matches('\n').count(), 2);
        let reencoded: Vec<u8> = decoded
            .chars()
            .flat_map(|c| {
                let code = c as u32;
                if (ESCAPE_BASE + 0x80..=ESCAPE_BASE + 0xFF).contains(&code) {
                    vec![(code - ESCAPE_BASE) as u8]
                } else {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf).as_bytes().to_vec()
                }
            })
            .collect();
        assert_eq!(reencoded, source.to_vec());
    }

    #[test]
    fn valid_utf8_is_borrowed_unchanged() {
        let source = b"int main(void) { return 0; }\n";
        match decode_source_bytes(source) {
            Cow::Borrowed(text) => assert_eq!(text, std::str::from_utf8(source).unwrap()),
            Cow::Owned(_) => panic!("valid UTF-8 must not be copied"),
        }
    }
}
