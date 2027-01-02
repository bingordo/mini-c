//! Use the same byte-preserving decoder for root and included C sources.

pub use mini_c_syntax::source_charset::decode_source_bytes;

#[cfg(test)]
mod tests {
    use super::*;
    use mini_c_syntax::source_charset::ESCAPE_BASE;
    use std::borrow::Cow;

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
