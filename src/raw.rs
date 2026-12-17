// Raw bytes in scripts.
//
// The parser works on `str`, but a sed script may contain bytes that are not
// UTF-8: a Latin-1 script such as `s/\xe9/e/` written with a literal 0xE9
// byte. GNU sed takes those bytes as they are, so we do too: `decode` maps
// each byte of an invalid UTF-8 sequence to a character in the last 256 code
// points of plane 16 (private use, U+10FF00..=U+10FFFF), and everything
// downstream — the regex translator, replacements, `a`/`i`/`c` text, `y`,
// file names — turns such a character back into its byte. A script that
// really contains one of these code points has it decoded to four such
// characters, one for each of its UTF-8 bytes, so it can't be mistaken for a
// single byte; `joined` recognizes the four where a whole character matters.

const BASE: u32 = 0x10_FF00;

/// Decode script bytes, mapping bytes that aren't valid UTF-8 to private-use
/// characters (see the module comment).
pub(crate) fn decode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            if raw_byte(c).is_some() {
                let mut buf = [0u8; 4];
                s.extend(c.encode_utf8(&mut buf).bytes().map(raw_char));
            } else {
                s.push(c);
            }
        }
        s.extend(chunk.invalid().iter().copied().map(raw_char));
    }
    s
}

/// How many mapped bytes [`joined`] reads.
pub(crate) const JOINED_LEN: usize = 4;

/// The character from U+10FF00 to U+10FFFF that `chars` starts with, as
/// [`decode`] writes it: one mapped byte for each of its UTF-8 bytes.
pub(crate) fn joined(chars: &[char]) -> Option<char> {
    let mut bytes = [0u8; JOINED_LEN];
    for (byte, &c) in bytes.iter_mut().zip(chars.get(..JOINED_LEN)?) {
        *byte = raw_byte(c)?;
    }
    std::str::from_utf8(&bytes).ok()?.chars().next()
}

/// The byte a character stands for, if it is one of the mapped bytes.
pub(crate) fn raw_byte(c: char) -> Option<u8> {
    let v = c as u32;
    (BASE..=BASE + 0xFF).contains(&v).then(|| (v - BASE) as u8)
}

/// The character standing for a raw byte.
pub(crate) fn raw_char(b: u8) -> char {
    char::from_u32(BASE + u32::from(b)).expect("plane 16 is valid")
}

/// Append `c` to `out` as bytes: a mapped byte as that byte, any other
/// character as UTF-8.
pub(crate) fn push_char(out: &mut Vec<u8>, c: char) {
    match raw_byte(c) {
        Some(b) => out.push(b),
        None => {
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
}

/// Encode a decoded script string back to bytes.
pub(crate) fn encode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        push_char(&mut out, c);
    }
    out
}

/// Turn a decoded string into an OS string (a file name or a command line),
/// byte for byte where the platform allows it.
pub(crate) fn to_os_string(s: &str) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(encode(s))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(&encode(s)).into_owned().into()
    }
}

/// The bytes of an OS string (a command-line argument), decoded for the
/// parser.
pub(crate) fn decode_os(s: &std::ffi::OsStr) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        decode(s.as_bytes())
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().into_owned()
    }
}

/// The bytes of a path, for output (the `F` command).
pub(crate) fn path_bytes(p: &std::path::Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        p.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        p.display().to_string().into_bytes()
    }
}

/// A path from its bytes (lossy where paths aren't byte strings).
pub(crate) fn path_from_bytes(bytes: Vec<u8>) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(bytes).into()
    }
    #[cfg(not(unix))]
    {
        String::from_utf8_lossy(&bytes).into_owned().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let bytes = b"s/\xe9/e/ \xff\xfe caf\xc3\xa9";
        let s = decode(bytes);
        assert_eq!(s.chars().filter(|&c| raw_byte(c).is_some()).count(), 3);
        assert!(s.contains("café"));
        assert_eq!(encode(&s), bytes);
        // A real character from the range used for the mapping.
        let s = decode("a\u{10FFFF}\u{10FF00}".as_bytes());
        let chars: Vec<char> = s.chars().collect();
        assert_eq!(chars.len(), 9);
        assert_eq!(joined(&chars[1..]), Some('\u{10FFFF}'));
        assert_eq!(joined(&chars[2..]), None);
        assert_eq!(encode(&s), "a\u{10FFFF}\u{10FF00}".as_bytes());
    }
}
