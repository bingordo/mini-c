//! Single source of truth for the supported C integer character constants.
//! C character constants have type int. Only ASCII execution characters,
//! standard single-byte escapes, 1-3 digit octal and hex escapes up to 0xff
//! are currently accepted. Multicharacter/wide/unicode literals are rejected.
//! The caller provides the entire quoted token including its delimiters.

/// Decode one ASCII escape prefix beginning with its backslash.
/// Returns the decoded byte and how many bytes of `bytes` were consumed,
/// including the leading backslash. Octal escapes consume at most three
/// octal digits; hexadecimal escapes consume every following hex digit.
pub(crate) fn decode_escape(bytes: &[u8]) -> Result<(u8, usize), &'static str> {
    if bytes.first() != Some(&b'\\') {
        return Err("unsupported character escape");
    }
    if bytes.len() < 2 {
        return Err("truncated character escape");
    }
    let second = bytes[1];
    if !second.is_ascii() {
        return Err("unsupported character escape");
    }
    match second {
        b'0'..=b'7' => {
            let mut result = 0u32;
            let mut consumed = 1usize;
            while consumed < 4 && consumed < bytes.len() {
                let digit = bytes[consumed];
                if !matches!(digit, b'0'..=b'7') { break; }
                result = result * 8 + u32::from(digit - b'0');
                consumed += 1;
            }
            if result > 255 {
                return Err("octal character escape exceeds supported byte value");
            }
            Ok((result as u8, consumed))
        }
        b'x' => {
            let mut result = 0u32;
            let mut consumed = 2usize;
            while consumed < bytes.len() {
                let digit = bytes[consumed];
                let digit_value = match digit {
                    b'0'..=b'9' => u32::from(digit - b'0'),
                    b'a'..=b'f' => u32::from(digit - b'a' + 10),
                    b'A'..=b'F' => u32::from(digit - b'A' + 10),
                    _ => break,
                };
                result = result.checked_mul(16)
                    .and_then(|value| value.checked_add(digit_value))
                    .ok_or("hex character escape exceeds supported byte value")?;
                if result > 255 {
                    return Err("hex character escape exceeds supported byte value");
                }
                consumed += 1;
            }
            if consumed == 2 {
                return Err(if bytes.len() == 2 {
                    "hex character escape requires a hex digit"
                } else {
                    "invalid hex character escape"
                });
            }
            Ok((result as u8, consumed))
        }
        b'a' => Ok((7, 2)),
        b'b' => Ok((8, 2)),
        b'f' => Ok((12, 2)),
        b'n' => Ok((10, 2)),
        b'r' => Ok((13, 2)),
        b't' => Ok((9, 2)),
        b'v' => Ok((11, 2)),
        b'\\' => Ok((92, 2)),
        b'\'' => Ok((39, 2)),
        b'"' => Ok((34, 2)),
        b'?' => Ok((63, 2)),
        _ => Err("unsupported character escape"),
    }
}

pub fn parse_ascii_character(text: &str) -> Result<u64, &'static str> {
    let bytes=text.as_bytes();
    if bytes.len()<3 || bytes.first()!=Some(&b'\'') || bytes.last()!=Some(&b'\'') {
        return Err("invalid or unterminated character constant");
    }
    let inner=&bytes[1..bytes.len()-1];
    if inner.is_empty(){
        return Err("character constant requires a single ASCII character");
    }
    if !inner.is_ascii(){
        // A raw source byte that is not valid UTF-8 arrives as one
        // private-use escape character (see crate::source_charset);
        // recover the original byte so legacy-encoded character constants
        // keep the exact value GCC passes through. Any other non-ASCII
        // text remains rejected.
        if let Ok(spelling)=std::str::from_utf8(inner){
            let mut chars=spelling.chars();
            if let (Some(c),None)=(chars.next(),chars.next()){
                if let Some(byte)=crate::source_charset::escaped_source_byte(c){
                    return Ok(u64::from(byte));
                }
            }
        }
        return Err("character constant requires a single ASCII character");
    }
    if inner[0]!=b'\\' {
        if inner.len()==1 && inner[0]!=b'\'' && inner[0]!=b'\n' && inner[0]!=b'\r' {
            return Ok(u64::from(inner[0]));
        }
        return Err("multicharacter and unescaped character constants are unsupported");
    }
    if inner.len() < 2 {
        return Err("truncated character escape");
    }
    // Preserve the character-constant diagnostic priority for octal escapes
    // with extra or non-octal trailing bytes before checking byte range.
    if matches!(inner[1], b'0'..=b'7')
        && (inner.len() > 4 || inner[1..].iter().any(|&b| !matches!(b, b'0'..=b'7')))
    {
        return Err("octal character escape requires one to three octal digits");
    }
    let (value, consumed) = decode_escape(inner)?;
    if consumed != inner.len() {
        return Err(match inner[1] {
            b'0'..=b'7' => "octal character escape requires one to three octal digits",
            b'x' => "invalid hex character escape",
            _ => "unsupported character escape",
        });
    }
    Ok(u64::from(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_escape_prefix_reports_decoded_byte_and_consumption() {
        assert_eq!(decode_escape(b"\\nrest"), Ok((10, 2)));
        assert_eq!(decode_escape(b"\\08"), Ok((0, 2)));
        assert_eq!(decode_escape(b"\\1234"), Ok((0o123, 4)));
        assert_eq!(decode_escape(b"\\x0041z"), Ok((65, 6)));
        assert_eq!(decode_escape(b"\\x000000000000000041z"), Ok((65, 20)));
        assert_eq!(decode_escape(b"\\"), Err("truncated character escape"));
        assert_eq!(decode_escape(b"\\400"), Err("octal character escape exceeds supported byte value"));
        assert_eq!(decode_escape(b"\\x"), Err("hex character escape requires a hex digit"));
        assert_eq!(decode_escape(b"\\xg"), Err("invalid hex character escape"));
    }
    #[test]
    fn c_character_constants() {
        for (text,value) in [
            ("' '",32),("'a'",97),("'0'",48),("'+'",43),
            (r"'\n'",10),(r"'\t'",9),(r"'\''",39),
            (r"'\\'",92),(r"'\0'",0),(r"'\377'",255),
            (r"'\x41'",65),(r"'\x7f'",127),(r"'\xFF'",255),
        ] {
            assert_eq!(parse_ascii_character(text),Ok(value),"{text}");
        }
    }
    #[test]
    fn malformed_constants_preserve_diagnostics_and_prefix_limits(){
        for (text, reason) in [
            (r"'\08'", "octal character escape requires one to three octal digits"),
            (r"'\4008'", "octal character escape requires one to three octal digits"),
            (r"'\x4g'", "invalid hex character escape"),
            (r"'\nx'", "unsupported character escape"),
            (r"'\x'", "hex character escape requires a hex digit"),
            (r"'\xg'", "invalid hex character escape"),
            (r"'\400'", "octal character escape exceeds supported byte value"),
            (r"'\x100'", "hex character escape exceeds supported byte value"),
            (r"'\xFFFFFFFFFFFFFFFFFFFFFFFF'", "hex character escape exceeds supported byte value"),
        ] {
            assert_eq!(parse_ascii_character(text), Err(reason), "{text}");
        }
        assert_eq!(parse_ascii_character(r"'\x000000000000000041'"), Ok(65));
        assert_eq!(parse_ascii_character(r"'\000'"), Ok(0));
        assert_eq!(parse_ascii_character(r"'\377'"), Ok(255));
    }
    #[test]
    fn malformed_constants_fail_without_panic(){
        for text in [
            "''","'ab'","'unterminated",r"'\x'",r"'\777'",
            r"'\x100'",r"'\q'",r"'\999'",r"'\400'",r"'\8'",
            "'β'",r"'\xFFFFFFFFFFFFFFFFFFFFFFFF'",
            "'\n'",
        ] {
            assert!(parse_ascii_character(text).is_err(),"{text}");
        }
    }
    #[test]
    fn escaped_source_bytes_keep_their_value(){
        // A legacy-encoded raw byte arrives as one private-use escape
        // character and recovers its original value, as GCC does.
        let escaped='\u{e0b2}';
        assert_eq!(parse_ascii_character(&format!("'{escaped}'")),Ok(0xB2));
        // Genuine non-ASCII text and multi-char escape runs stay rejected.
        assert!(parse_ascii_character("'\u{e9}'").is_err());
        assert!(parse_ascii_character(&format!("'{escaped}{escaped}'")).is_err());
    }
}
