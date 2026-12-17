// Translation of sed regex dialects into Rust `regex` syntax.
//
// GNU sed defaults to POSIX *basic* regular expressions (BRE), where
// `\(...\)` groups, `\{m,n\}` is an interval, and bare `( ) { } + ? |`
// are literals; `-E` switches to *extended* REs (ERE), which is what the
// Rust `regex` crate speaks natively. `translate_pattern` rewrites a sed
// pattern into equivalent `regex` syntax, swapping the escaped/unescaped
// meaning of the metacharacters in BRE mode.
//
// Both modes also normalize GNU sed's character escapes — `\xHH` (hex),
// `\oNNN` (octal), and `\dNNN` (decimal) — into `\x{..}` regex syntax.

/// Parse up to `max` digits of the given radix starting at `chars[*i]`,
/// advancing `*i` past them. Returns `None` if no digit is present.
pub(crate) fn parse_digits(chars: &[char], i: &mut usize, radix: u32, max: usize) -> Option<u32> {
    let mut val: u32 = 0;
    let mut n = 0;
    while n < max {
        match chars.get(*i).and_then(|c| c.to_digit(radix)) {
            Some(d) => {
                val = val * radix + d;
                *i += 1;
                n += 1;
            }
            None => break,
        }
    }
    if n == 0 { None } else { Some(val) }
}

/// Parse the digits of a `\xHH` / `\oNNN` / `\dNNN` character escape
/// (after the letter), returning the decoded value. `None` if no digit
/// of the right radix follows.
pub(crate) fn parse_escape_value(kind: char, chars: &[char], i: &mut usize) -> Option<u32> {
    let (radix, max) = match kind {
        'x' => (16, 2),
        'o' => (8, 3),
        _ => (10, 3),
    };
    // GNU keeps the low byte of a larger value: `\o777` is 0xFF and
    // `\d300` is 0x2C.
    parse_digits(chars, i, radix, max).map(|v| v & 0xFF)
}

/// Decode a GNU `\cX` control escape: `X` is upper-cased and its bit 6
/// flipped, so `\cA` and `\ca` are both 0x01 and `\c?` is DEL.
pub(crate) fn control_char(c: char) -> Option<u32> {
    c.is_ascii().then(|| (c.to_ascii_uppercase() as u32) ^ 0x40)
}

/// GNU's message for `\c\` followed by anything but another backslash.
pub(crate) const RECURSIVE_CONTROL: &str = "recursive escaping after \\c not allowed";

/// Decode the `X` of `\cX` at `chars[*i]`, advancing past it. `\c\\` (an
/// escaped backslash) is control-backslash, 0x1C, and uses both
/// backslashes; any other escape there (`\c\d`) is an error, as in GNU.
/// `None` if nothing that can be a control character follows.
pub(crate) fn parse_control(chars: &[char], i: &mut usize) -> Result<Option<u32>, String> {
    let Some((&c, v)) = chars.get(*i).and_then(|c| Some((c, control_char(*c)?))) else {
        return Ok(None);
    };
    *i += 1;
    if c == '\\' {
        match chars.get(*i) {
            Some('\\') => *i += 1,
            Some('\n') | None => {}
            Some(_) => return Err(RECURSIVE_CONTROL.into()),
        }
    }
    Ok(Some(v))
}

/// The decoded text of a pattern, outside its bracket expressions.
#[derive(Default)]
struct Decoded {
    out: String,
    /// `out` ends with a backslash that escapes whatever comes next: one
    /// that was itself decoded (`\x5c`), or that such a one left over.
    escaping: bool,
}

impl Decoded {
    /// Add a character as the regex parser is to see it. An escaped letter
    /// isn't decoded a second time: `\x5cn` is an escaped `n`, not a newline.
    fn push(&mut self, c: char) {
        if self.escaping {
            self.escaping = false;
            if "afnrtvxodc".contains(c) {
                self.out.pop();
            }
        } else if c == '\\' {
            self.escaping = true;
        }
        self.out.push(c);
    }
}

/// Replace the `\xHH`, `\oNNN`, `\dNNN` and `\cX` escapes of a pattern with
/// the characters they stand for. As in GNU sed this happens before the
/// pattern is read as a regex, so the character has its usual meaning there:
/// `a\x2a` is `a*`, and `\x5e` is an anchor. Only a backslash inside a
/// bracket expression is kept literal. Values above 0x7F are bytes, and
/// neighbouring ones that make up a UTF-8 character become that character.
fn expand_char_escapes(pattern: &str, posix: bool) -> Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut decoded = Decoded::default();
    let mut in_bracket = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match (c, chars.get(i).copied()) {
            ('\\', Some(kind @ ('x' | 'o' | 'd' | 'c'))) if !(posix && in_bracket) => {
                let mut after = i + 1;
                let value = if kind == 'c' {
                    parse_control(&chars, &mut after)?
                } else {
                    parse_escape_value(kind, &chars, &mut after)
                };
                match value.and_then(|v| u8::try_from(v).ok()) {
                    Some(b'\\') if in_bracket => decoded.out.push_str("\\\\"),
                    Some(b) => {
                        let c = if b.is_ascii() {
                            char::from(b)
                        } else {
                            crate::raw::raw_char(b)
                        };
                        if in_bracket {
                            decoded.out.push(c);
                        } else {
                            decoded.push(c);
                        }
                    }
                    // With no value the letter stands for itself.
                    None if decoded.escaping => {
                        decoded.push(if kind == 'c' { '\\' } else { kind });
                        after = i + 1;
                    }
                    None => {
                        decoded.out.push(c);
                        decoded.out.push(kind);
                        after = i + 1;
                    }
                }
                i = after;
            }
            // After a decoded backslash, what the source escapes comes next.
            ('\\', Some(next)) if decoded.escaping => {
                match next {
                    'a' => decoded.push('\x07'),
                    'f' => decoded.push('\x0c'),
                    'n' => decoded.push('\n'),
                    'r' => decoded.push('\r'),
                    't' => decoded.push('\t'),
                    'v' => decoded.push('\x0b'),
                    _ => {
                        decoded.push('\\');
                        decoded.push(next);
                    }
                }
                i += 1;
            }
            (_, _) if decoded.escaping => decoded.push(c),
            // Any other escape is left alone, both characters of it. In a
            // bracket expression only `\\` is one.
            ('\\', Some(next)) if !in_bracket || (next == '\\' && !posix) => {
                decoded.out.push(c);
                decoded.out.push(next);
                i += 1;
            }
            ('[', Some(kind @ (':' | '.' | '='))) if in_bracket => {
                // `[:alpha:]` and the like: its `]` doesn't end the bracket
                // expression.
                let end = (i + 1..chars.len())
                    .find(|&j| chars[j] == kind && chars.get(j + 1) == Some(&']'))
                    .map_or(chars.len(), |j| j + 2);
                decoded.out.push(c);
                decoded.out.extend(&chars[i..end]);
                i = end;
            }
            ('[', _) if !in_bracket => {
                in_bracket = true;
                decoded.out.push(c);
                // A `]` first in the list is a member.
                for first in ['^', ']'] {
                    if chars.get(i) == Some(&first) {
                        decoded.out.push(first);
                        i += 1;
                    }
                }
            }
            _ => {
                if c == ']' {
                    in_bracket = false;
                }
                decoded.out.push(c);
            }
        }
    }
    Ok(crate::raw::decode(&crate::raw::encode(&decoded.out)))
}

/// A class with no characters: it never matches.
const NOTHING: &str = "[^\\x00-\\x{10FFFF}]";

/// Push `c` as a literal, escaping it if the regex crate would read it as
/// syntax.
fn push_literal(out: &mut String, c: char) {
    if let Some(b) = crate::raw::raw_byte(c) {
        out.push_str(&format!("(?-u:\\x{b:02X})"));
        return;
    }
    let mut buf = [0u8; 4];
    out.push_str(&regex::escape(c.encode_utf8(&mut buf)));
}

/// Translate a sed regex (BRE, or ERE when `extended`) into the syntax of
/// the `regex` crate.
///
/// The pattern reaches here after the parser has decoded `\n` and
/// `\<delimiter>`. What remains is translated so the regex crate reads it
/// the way GNU sed would:
///
/// * BRE metacharacters swap meaning: `\(`, `\)`, `\{`, `\}`, `\|`, `\+`,
///   `\?` are operators and the bare characters are literals. A `*`, `\+`,
///   `\?` or `\{` with nothing to repeat is a literal.
/// * In BRE, `^` anchors only at the start of the pattern or of a
///   subexpression, and `$` only at the end or before `\)` / `\|`.
/// * GNU escapes: `\w \W \s \S \b \B`, `\<` and `\>` (word start and end),
///   `` \` `` and `\'` (start and end of the pattern space), `\n \t \r \f
///   \v \a`, `\cX`, `\dNNN`, `\oNNN`, `\xHH`. Any other escaped character
///   is that character, literally.
/// * Bracket expressions follow POSIX: see [`translate_bracket`].
#[cfg(test)]
pub(crate) fn translate_pattern(pattern: &str, extended: bool) -> String {
    translate_pattern_mode(pattern, extended, false, false).expect("valid pattern")
}

/// What the last piece of a pattern was, for the repetition rules.
#[derive(Clone, Copy, PartialEq)]
enum Piece {
    /// Nothing repeatable: the start, an anchor, `\(` or `\|`.
    None,
    /// An atom (a character, class, escape or group) without a quantifier.
    Atom,
    /// An atom with a quantifier.
    Quantified,
}

/// Append quantifier `q` to the atom starting at `atom_start` in `out`.
/// A second quantifier on the same atom wraps the first in a group, so
/// `a*?` means `(a*)?` as in POSIX, not Rust's lazy `*?`.
fn push_quantifier(out: &mut String, q: &str, atom_start: usize, piece: Piece) {
    if piece == Piece::Quantified {
        out.insert_str(atom_start, "(?:");
        out.push(')');
    }
    out.push_str(q);
}

/// Read an interval's bounds starting at `chars[i]` (just after the
/// opening brace) up to `close` (`\}` in BRE, `}` in ERE). Returns the
/// interval in Rust syntax and the index after it, or `None` if it isn't
/// a well-formed interval.
fn read_interval(chars: &[char], i: usize, bre: bool) -> Option<(String, usize)> {
    let mut j = i;
    let mut q = String::from("{");
    while let Some(&c) = chars.get(j) {
        if c.is_ascii_digit() || c == ',' {
            q.push(c);
            j += 1;
        } else {
            break;
        }
    }
    let closed = if bre {
        chars.get(j) == Some(&'\\') && chars.get(j + 1) == Some(&'}')
    } else {
        chars.get(j) == Some(&'}')
    };
    if !closed || q.len() == 1 {
        return None;
    }
    // GNU allows a missing minimum (`{,n}`, `{,}`); the regex crate needs it.
    if q.as_bytes()[1] == b',' {
        q.insert(1, '0');
    }
    q.push('}');
    Some((q, j + if bre { 2 } else { 1 }))
}

/// GNU's error for a malformed interval whose bounds start at `chars[i]`:
/// "Invalid content" if it is closed somewhere, else "Unmatched".
fn interval_error(chars: &[char], i: usize, bre: bool) -> String {
    let rest = &chars[i.min(chars.len())..];
    let closed = if bre {
        rest.windows(2).any(|w| w == ['\\', '}'])
    } else {
        rest.contains(&'}')
    };
    if closed {
        "Invalid content of \\{\\}".into()
    } else {
        "Unmatched \\{".into()
    }
}

/// [`translate_pattern`], for the `M` (multi-line) mode when `multiline`
/// is set: there, as in GNU sed, a negated bracket expression doesn't
/// match a newline (and `.` doesn't either, which the regex builder sees
/// to). With `null_data` (-z) as well, neither matches a NUL, the line
/// separator there. An error is a pattern GNU rejects that the regex crate
/// would accept.
#[cfg(test)]
pub(crate) fn translate_pattern_mode(
    pattern: &str,
    extended: bool,
    multiline: bool,
    null_data: bool,
) -> Result<String, String> {
    let syntax = Syntax {
        extended,
        multiline,
        null_data,
        posix: false,
        match_nul: false,
    };
    translate_pattern_full(pattern, syntax).map(|t| t.regex)
}

/// The options that change how a pattern is read.
#[derive(Clone, Copy)]
pub(crate) struct Syntax {
    /// ERE (`-E`) instead of BRE.
    pub extended: bool,
    /// The `M` flag.
    pub multiline: bool,
    /// `-z`.
    pub null_data: bool,
    /// `--posix`: a backslash in a bracket expression is always itself, so
    /// `[\n]` is a backslash or an `n`.
    pub posix: bool,
    /// With `multiline` and `null_data`: let `.`, `\x00` and a bracket
    /// expression that lists it match a NUL. See [`Translated::for_address`].
    pub match_nul: bool,
}

/// A translated pattern.
pub(crate) struct Translated {
    /// The Rust regex.
    pub regex: String,
    /// Whether GNU sed (glibc) matches the pattern a character at a time
    /// rather than a byte at a time, so that a match can't start inside a
    /// multibyte character. glibc's `optimize_utf8` runs a
    /// pattern byte-wise when it holds only ASCII-safe pieces: literals,
    /// line and buffer anchors, `.`, and bracket expressions of single
    /// ASCII characters. Word anchors, `\w \W \s \S` and other bracket
    /// expressions (negated, ranges, classes, non-ASCII members) force
    /// character steps, unless repeated `{0}` (glibc drops those). `I`
    /// forces them too; the caller adds that.
    pub char_steps: bool,
    /// The regex that says whether an address matches, if it is another
    /// one. With -z and `M`, GNU searches a record at a time for an `s`, but
    /// for an address, which needs no positions, it first tries the whole
    /// pattern space, where a NUL is a character like any other. It can't do
    /// that for the patterns of `char_steps`.
    pub for_address: Option<String>,
    /// How many groups the pattern has. The regex crate's own count leaves
    /// out those repeated `{0}` times.
    pub groups: usize,
}

/// [`translate_pattern_mode`], also reporting [`Translated::char_steps`].
pub(crate) fn translate_pattern_full(pattern: &str, syntax: Syntax) -> Result<Translated, String> {
    let Syntax {
        extended,
        multiline,
        null_data,
        posix,
        match_nul,
    } = syntax;
    // With -z and `M`, GNU searches each NUL-terminated record of the pattern
    // space on its own: nothing matches a NUL, and the buffer anchors are
    // those of the record. (`match_nul` is for addresses.)
    let by_record = multiline && null_data;
    const BAD_REPEAT: &str = "Invalid preceding regular expression";
    let chars: Vec<char> = expand_char_escapes(pattern, posix)?.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut i = 0;
    // BRE bookkeeping: `^` anchors and a leading `*` is literal only at the
    // start of the pattern or of a subexpression (after `\(` or `\|`).
    let mut at_subexpr_start = true;
    // The last piece, and where in `out` its atom starts.
    let mut piece = Piece::None;
    let mut atom_start = 0;
    // Where in `out` each open group starts, and `char_steps` before it.
    let mut groups: Vec<(usize, bool)> = Vec::new();
    let mut group_count = 0;
    // See Translated::char_steps; and its value before the last atom, to
    // undo it when that atom is repeated zero times.
    let mut char_steps = false;
    let mut steps_before_atom = false;

    while i < chars.len() {
        let c = chars[i];
        let item_start = out.len();
        let steps_before_item = char_steps;
        // What this item is; `None` for an anchor or other non-atom.
        let mut next_piece = Piece::Atom;
        match c {
            '\\' if i + 1 < chars.len() => {
                let next = chars[i + 1];
                i += 2;
                match next {
                    // `\x`, `\o`, `\d` and `\c` with a value are gone by now
                    // (see `expand_char_escapes`). Bare `\d` keeps the Rust
                    // regex digit-class meaning; the others are the letter.
                    'd' => out.push_str("\\d"),
                    'c' if i >= chars.len() => return Err("Trailing backslash".into()),
                    '(' if !extended => {
                        out.push('(');
                        groups.push((item_start, char_steps));
                        group_count += 1;
                        at_subexpr_start = true;
                        piece = Piece::None;
                        continue;
                    }
                    '|' if !extended => {
                        out.push('|');
                        at_subexpr_start = true;
                        piece = Piece::None;
                        continue;
                    }
                    ')' if !extended => {
                        out.push(')');
                        if let Some((start, steps)) = groups.pop() {
                            atom_start = start;
                            steps_before_atom = steps;
                            piece = Piece::Atom;
                            at_subexpr_start = false;
                            continue;
                        }
                    }
                    '{' if !extended => match piece {
                        Piece::Atom => match read_interval(&chars, i, true) {
                            Some((q, after)) => {
                                i = after;
                                if is_zero_interval(&q) {
                                    char_steps = steps_before_atom;
                                }
                                push_quantifier(&mut out, &q, atom_start, piece);
                                next_piece = Piece::Quantified;
                            }
                            None => return Err(interval_error(&chars, i, true)),
                        },
                        // GNU rejects an interval with nothing to repeat, or
                        // on top of another repetition.
                        Piece::Quantified | Piece::None => return Err(BAD_REPEAT.into()),
                    },
                    '+' | '?' if !extended => {
                        if piece == Piece::None {
                            push_literal(&mut out, next);
                        } else {
                            push_quantifier(&mut out, &next.to_string(), atom_start, piece);
                            next_piece = Piece::Quantified;
                        }
                    }
                    'W' | 'S' if by_record => {
                        out.push_str(if next == 'W' {
                            "[^\\w\\x00]"
                        } else {
                            "[^\\s\\x00]"
                        });
                        char_steps = true;
                    }
                    'w' | 'W' | 's' | 'S' | 'b' | 'B' | 'n' | 't' | 'r' | 'f' | 'v' | 'a' => {
                        out.push('\\');
                        out.push(next);
                        if matches!(next, 'b' | 'B') {
                            next_piece = Piece::None;
                        }
                        if matches!(next, 'w' | 'W' | 's' | 'S' | 'b' | 'B') {
                            char_steps = true;
                        }
                    }
                    '<' => {
                        out.push_str("\\b{start}");
                        char_steps = true;
                        next_piece = Piece::None;
                    }
                    '>' => {
                        out.push_str("\\b{end}");
                        char_steps = true;
                        next_piece = Piece::None;
                    }
                    '`' => {
                        out.push_str(if by_record { "^" } else { "\\A" });
                        next_piece = Piece::None;
                    }
                    '\'' => {
                        out.push_str(if by_record { "$" } else { "\\z" });
                        next_piece = Piece::None;
                    }
                    // Backreferences: pass through so the regex crate
                    // reports that they are unsupported.
                    '1'..='9' => {
                        out.push('\\');
                        out.push(next);
                    }
                    '\0' if by_record && !match_nul => out.push_str(NOTHING),
                    // Any other escaped character stands for itself.
                    other => match crate::raw::joined(&chars[i - 1..]) {
                        Some(whole) => {
                            out.push(whole);
                            i += crate::raw::JOINED_LEN - 1;
                        }
                        None => push_literal(&mut out, other),
                    },
                }
            }
            '\\' => {
                return Err("Trailing backslash".into());
            }
            '\n' => {
                out.push_str("\\n");
                i += 1;
            }
            '[' => {
                let start = i;
                translate_bracket(&chars, &mut i, &mut out, syntax)?;
                if !is_simple_bracket(&chars[start..i]) {
                    char_steps = true;
                }
            }
            '(' | ')' | '{' | '}' | '+' | '?' | '|' if !extended => {
                // Literal in BRE
                out.push('\\');
                out.push(c);
                i += 1;
            }
            '^' if !extended => {
                if at_subexpr_start {
                    out.push('^');
                    next_piece = Piece::None;
                } else {
                    out.push_str("\\^");
                }
                i += 1;
            }
            '$' if !extended => {
                // Anchor only at end of pattern or before `\)` / `\|`
                let is_anchor = matches!(
                    (chars.get(i + 1), chars.get(i + 2)),
                    (None, _) | (Some('\\'), Some(')' | '|'))
                );
                if is_anchor {
                    out.push('$');
                    next_piece = Piece::None;
                } else {
                    out.push_str("\\$");
                }
                i += 1;
            }
            '*' if !extended => {
                i += 1;
                match piece {
                    // A `*` with nothing to repeat is literal in BRE.
                    Piece::None => out.push_str("\\*"),
                    Piece::Atom => {
                        push_quantifier(&mut out, "*", atom_start, piece);
                        next_piece = Piece::Quantified;
                    }
                    Piece::Quantified => return Err(BAD_REPEAT.into()),
                }
            }
            '(' if extended => {
                out.push('(');
                i += 1;
                groups.push((item_start, char_steps));
                group_count += 1;
                at_subexpr_start = true;
                piece = Piece::None;
                continue;
            }
            '|' if extended => {
                out.push('|');
                i += 1;
                at_subexpr_start = true;
                piece = Piece::None;
                continue;
            }
            ')' if extended => {
                out.push(')');
                i += 1;
                if let Some((start, steps)) = groups.pop() {
                    atom_start = start;
                    steps_before_atom = steps;
                    piece = Piece::Atom;
                    at_subexpr_start = false;
                    continue;
                }
            }
            // In ERE a repetition operator always needs something to repeat
            // (GNU: "Invalid preceding regular expression", also after an
            // anchor, `(` or `|`), and `{` always starts an interval.
            '*' | '+' | '?' | '{' if extended && piece == Piece::None => {
                return Err(BAD_REPEAT.into());
            }
            '*' | '+' | '?' if extended => {
                i += 1;
                push_quantifier(&mut out, &c.to_string(), atom_start, piece);
                next_piece = Piece::Quantified;
            }
            '{' if extended => match read_interval(&chars, i + 1, false) {
                Some((q, after)) => {
                    i = after;
                    if is_zero_interval(&q) {
                        char_steps = steps_before_atom;
                    }
                    push_quantifier(&mut out, &q, atom_start, piece);
                    next_piece = Piece::Quantified;
                }
                None => return Err(interval_error(&chars, i + 1, false)),
            },
            '\0' if by_record && !match_nul => {
                out.push_str(NOTHING);
                i += 1;
            }
            // -z with M: `.` matches neither line separator (NUL, and the
            // newline GNU still excludes).
            '.' if by_record => {
                out.push_str(if match_nul { "[^\\n]" } else { "[^\\n\\x00]" });
                i += 1;
            }
            '^' | '$' if extended => {
                out.push(c);
                i += 1;
                next_piece = Piece::None;
            }
            c if crate::raw::raw_byte(c).is_some() => {
                if let Some(whole) = crate::raw::joined(&chars[i..]) {
                    out.push(whole);
                    i += crate::raw::JOINED_LEN;
                } else {
                    push_literal(&mut out, c);
                    i += 1;
                }
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
        if next_piece == Piece::Atom {
            atom_start = item_start;
            steps_before_atom = steps_before_item;
        }
        piece = next_piece;
        at_subexpr_start = false;
    }
    let mut for_address = None;
    if by_record && !match_nul && !char_steps {
        let syntax = Syntax {
            match_nul: true,
            ..syntax
        };
        let whole = translate_pattern_full(pattern, syntax)?.regex;
        if whole != out {
            for_address = Some(whole);
        }
    }
    Ok(Translated {
        regex: out,
        for_address,
        char_steps,
        groups: group_count,
    })
}

/// Whether an interval quantifier repeats exactly zero times.
fn is_zero_interval(q: &str) -> bool {
    q == "{0}" || q == "{0,0}"
}

/// Whether a bracket expression (`[` to `]` inclusive) is one glibc keeps
/// byte-wise in UTF-8: not negated, and only single ASCII characters, `[.c.]`
/// included (no ranges, no `[:class:]` or `[=c=]`); see
/// [`Translated::char_steps`].
fn is_simple_bracket(bracket: &[char]) -> bool {
    let Some(inner) = bracket.get(1..bracket.len().saturating_sub(1)) else {
        return false;
    };
    if inner.first() == Some(&'^') || inner.iter().any(|c| !c.is_ascii()) {
        return false;
    }
    // Each member, and whether it is a bare `-`, which makes a range when it
    // is between two others.
    let mut dashes = Vec::new();
    let mut rest = inner;
    while let [c, tail @ ..] = rest {
        rest = match (c, tail) {
            ('[', [':' | '=', ..]) => return false,
            ('[', ['.', _, '.', ']', after @ ..]) => {
                dashes.push(false);
                after
            }
            _ => {
                dashes.push(*c == '-');
                tail
            }
        };
    }
    !dashes
        .iter()
        .enumerate()
        .any(|(k, &dash)| dash && k > 0 && k + 1 < dashes.len())
}

/// Translate a bracket expression starting at `chars[*i] == '['`, leaving
/// `*i` after its closing `]`.
///
/// POSIX reads a bracket expression differently from the regex crate:
///
/// * A `]` first in the list (after an optional `^`) is a member.
/// * `[:class:]` becomes its Unicode members (see [`posix_class`]); `[=c=]`
///   and `[.c.]` become the character `c`.
/// * A `[` that doesn't open one of those is an ordinary member, and so are
///   `&`, `~` and a second `-`, which the regex crate would read as class
///   set operators.
/// * Backslash is an ordinary member, except that GNU decodes `\n`, `\t`,
///   `\r`, `\f`, `\v`, `\a`, `\cX`, `\dNNN`, `\oNNN` and `\xHH` there too.
///
/// In a UTF-8 locale GNU joins escaped bytes above 0x7F into characters
/// (`[\xc3\xa9]` is `[é]`); a byte that forms no character, escaped or
/// raw in the script, matches nothing, and is an error as a range endpoint.
fn translate_bracket(
    chars: &[char],
    i: &mut usize,
    out: &mut String,
    syntax: Syntax,
) -> Result<(), String> {
    // The class members, in Rust regex syntax. Bytes that aren't UTF-8
    // never get here: GNU, in a UTF-8 locale, lets no bracket expression
    // match them.
    let mut members = String::new();
    let mut ranges = Ranges::default();
    let mut negated = false;
    *i += 1;
    if chars.get(*i) == Some(&'^') {
        negated = true;
        *i += 1;
    }
    if chars.get(*i) == Some(&']') {
        ranges.member(&mut members, ']', "\\]")?;
        *i += 1;
    }
    let mut closed = false;
    while *i < chars.len() {
        let c = chars[*i];
        if c == '[' && matches!(chars.get(*i + 1), Some(':' | '.' | '=')) {
            let kind = chars[*i + 1];
            let start = *i + 2;
            let mut end = start;
            while end < chars.len() && !(chars[end] == kind && chars.get(end + 1) == Some(&']')) {
                end += 1;
            }
            let name = &chars[start..end.min(chars.len())];
            let name: String = match crate::raw::joined(name) {
                Some(whole) if name.len() == crate::raw::JOINED_LEN => whole.into(),
                _ => name.iter().collect(),
            };
            let whole = end - start > 1;
            let mut name_chars = name.chars();
            let terminated = end < chars.len();
            if terminated && kind == ':' && posix_class(&name).is_none() {
                return Err("Invalid character class name".into());
            }
            if terminated && kind != ':' && name.chars().count() != 1 {
                return Err("Invalid collation character".into());
            }
            *i = (end + 2).min(chars.len());
            match (kind, name_chars.next(), name_chars.next()) {
                // A non-UTF-8 script byte forms no character: nothing.
                ('.' | '=', Some(single), None)
                    if !whole && crate::raw::raw_byte(single).is_some() =>
                {
                    ranges.dropped(chars, *i)?;
                }
                ('.', Some(single), None) => {
                    ranges.member(&mut members, single, &class_escape(single))?;
                }
                ('=', Some(single), None) => {
                    ranges.class(&mut members, &class_escape(single))?;
                }
                _ => {
                    // Unterminated ones are caught below as an unclosed `[`.
                    ranges.class(&mut members, posix_class(&name).unwrap_or_default())?;
                }
            }
        } else if c == ']' {
            *i += 1;
            closed = true;
            break;
        } else if c == '\\' {
            *i += 1;
            // With --posix a backslash never escapes anything here.
            let next = chars.get(*i).copied().filter(|_| !syntax.posix);
            match next {
                Some(e @ ('n' | 't' | 'r' | 'f' | 'v' | 'a')) => {
                    *i += 1;
                    let ch = match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'f' => '\x0C',
                        'v' => '\x0B',
                        _ => '\x07',
                    };
                    ranges.member(&mut members, ch, &format!("\\{e}"))?;
                }
                // Without a valid value (`expand_char_escapes` took the
                // others) GNU drops the backslash, and the letter is read
                // as a member next.
                Some('x' | 'o' | 'd' | 'c') => {}
                Some('\\') => {
                    // `\\` is one backslash (GNU: `[\\n]` is `\` and `n`).
                    *i += 1;
                    ranges.member(&mut members, '\\', "\\\\")?;
                }
                _ => {
                    // A literal backslash; what follows is read normally.
                    ranges.member(&mut members, '\\', "\\\\")?;
                }
            }
        } else {
            *i += 1;
            match c {
                '-' => {
                    let at_end = matches!(chars.get(*i), None | Some(']'));
                    if !at_end && ranges.can_start() {
                        // The range operator.
                        ranges.start(&mut members);
                    } else if !at_end && ranges.after_range {
                        // GNU: `[a-c-e]`, `[[:alpha:]-z]`.
                        return Err("Invalid range end".into());
                    } else {
                        // A literal `-` (first, last, or a range end).
                        ranges.member(&mut members, '-', "\\-")?;
                    }
                }
                // A script byte that isn't UTF-8 forms no character: like an
                // escaped one, it matches nothing, and can't end a range.
                c if crate::raw::raw_byte(c).is_some() => {
                    if let Some(whole) = crate::raw::joined(&chars[*i - 1..]) {
                        *i += crate::raw::JOINED_LEN - 1;
                        ranges.member(&mut members, whole, &whole.to_string())?;
                    } else {
                        ranges.dropped(chars, *i)?;
                    }
                }
                c => ranges.member(&mut members, c, &class_escape(c))?,
            }
        }
    }
    if !closed {
        // GNU's message; reachable when an escaped `[` delimiter leaves a
        // bare `[` (`s[\[[X[`), or `\c]` eats the closing bracket.
        return Err("Unmatched [, [^, [:, [., or [=".into());
    }
    if negated {
        // A negated class matches one whole character not listed. Bytes that
        // aren't UTF-8 never match it (as `.` doesn't). In multi-line mode
        // it doesn't match a newline.
        if syntax.multiline {
            members.push_str("\\n");
            if syntax.null_data {
                members.push_str("\\x00");
            }
        }
        if members.is_empty() {
            out.push_str("(?s:.)");
        } else {
            out.push_str(&format!("[^{members}]"));
        }
    } else if members.is_empty() {
        // Every member was dropped: matches nothing.
        out.push_str(NOTHING);
    } else if syntax.multiline && syntax.null_data && !syntax.match_nul {
        out.push_str(&format!("[{members}&&[^\\x00]]"));
    } else {
        out.push_str(&format!("[{members}]"));
    }
    Ok(())
}

/// Range bookkeeping for [`translate_bracket`].
#[derive(Default)]
struct Ranges {
    /// The last member, if it was a single character that can start a
    /// range (not a class, and not the end of a range).
    last: Option<char>,
    /// The start of a range whose `-` has been read.
    from: Option<char>,
    /// The last member ended a range, or was a class (`[:alpha:]` or
    /// `[=a=]`): a `-` operator can't follow it.
    after_range: bool,
}

impl Ranges {
    fn can_start(&self) -> bool {
        self.from.is_none() && self.last.is_some()
    }

    fn start(&mut self, members: &mut String) {
        self.from = self.last.take();
        members.push('-');
    }

    /// Add a single character `ch`, written `text`: a plain member, or the
    /// end of a pending range, which must not come before its start.
    fn member(&mut self, members: &mut String, ch: char, text: &str) -> Result<(), String> {
        if let Some(from) = self.from.take() {
            if from > ch {
                return Err("Invalid range end".into());
            }
            self.after_range = true;
        } else {
            self.last = Some(ch);
            self.after_range = false;
        }
        members.push_str(text);
        Ok(())
    }

    /// Add a class like `[:alpha:]` or `[=a=]`, which can't be a range
    /// endpoint.
    fn class(&mut self, members: &mut String, text: &str) -> Result<(), String> {
        if self.from.is_some() {
            return Err("Invalid range end".into());
        }
        self.last = None;
        self.after_range = true;
        members.push_str(text);
        Ok(())
    }

    /// A member that forms no character (a lone byte above 0x7F) was
    /// dropped; `chars[next..]` follows it. As a range endpoint it is an
    /// error (GNU).
    fn dropped(&mut self, chars: &[char], next: usize) -> Result<(), String> {
        let range_follows =
            chars.get(next) == Some(&'-') && chars.get(next + 1).is_some_and(|c| *c != ']');
        if self.from.is_some() || range_follows {
            return Err("Invalid collation character".into());
        }
        self.last = None;
        self.after_range = false;
        Ok(())
    }
}

/// A character as a member of a Rust regex class: the characters special
/// there are escaped.
fn class_escape(c: char) -> String {
    match c {
        '\\' | ']' | '[' | '^' | '-' | '&' | '~' => format!("\\{c}"),
        _ => c.to_string(),
    }
}

/// The members of a POSIX character class, in Rust regex class syntax, or
/// `None` if there is no such class. They cover Unicode, as glibc's classes
/// do in a UTF-8 locale (the regex crate's own `[:alpha:]` is ASCII only):
/// digits of other scripts are letters, and everything printable that is
/// neither a letter nor a blank is punctuation.
fn posix_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "alnum" => r"\p{Alphabetic}\p{Nd}",
        "alpha" => r"\p{Alphabetic}[\p{Nd}&&[^0-9]]",
        "blank" => r"\t[\p{Zs}&&[^\x{A0}\x{2007}\x{202F}]]",
        "cntrl" => r"\p{Cc}\x{2028}\x{2029}",
        "digit" => "0-9",
        "graph" => r"[^\p{Cc}\p{Cn}\p{Z}]\x{A0}\x{2007}\x{202F}",
        "lower" => r"\p{Lowercase}",
        "print" => r"[^\p{Cc}\p{Cn}\x{2028}\x{2029}]",
        "punct" => r"[^\p{Alphabetic}\p{Nd}\p{Cc}\p{Cn}\p{Z}]\x{A0}\x{2007}\x{202F}",
        "space" => r"[\s&&[^\x{85}\x{A0}\x{2007}\x{202F}]]",
        "upper" => r"\p{Uppercase}\p{Lt}",
        "xdigit" => "0-9A-Fa-f",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracket_mixes_characters_and_raw_bytes() {
        // A lone high byte forms no character, so it matches nothing (GNU,
        // UTF-8 locale).
        assert_eq!(translate_pattern(r"[é\xff]", false), "[é]");
        assert_eq!(translate_pattern(r"[\xe9]", false), r"[^\x00-\x{10FFFF}]");
        // ...and as a range endpoint it is an error.
        for p in [r"[\x80-\xffa]", r"[a-\xff]", r"[\xe9-\xff]"] {
            assert_eq!(
                translate_pattern_mode(p, false, false, false).unwrap_err(),
                "Invalid collation character"
            );
        }
        assert_eq!(translate_pattern(r"[\xc3\xa9-\xc3\xab]", false), "[é-ë]");
        assert_eq!(translate_pattern(r"[-\xff]", false), r"[\-]");
        assert_eq!(translate_pattern(r"[^\xe9]", false), "(?s:.)");
        assert_eq!(translate_pattern(r"[^a\xe9]", false), "[^a]");
    }

    #[test]
    fn stacked_quantifiers_wrap_the_first() {
        // GNU: `\?`/`\+` may follow a BRE quantifier; every ERE stacking
        // is allowed and greedy.
        assert_eq!(translate_pattern(r"a\+\?b", false), "(?:a+)?b");
        assert_eq!(translate_pattern(r"a*\?", false), "(?:a*)?");
        assert_eq!(translate_pattern(r"\(ab\)*\+", false), "(?:(ab)*)+");
        assert_eq!(translate_pattern(r"a\{1\}\?", false), "(?:a{1})?");
        assert_eq!(translate_pattern(r"x[ab]*\?", false), "x(?:[ab]*)?");
        assert_eq!(translate_pattern("a*?", true), "(?:a*)?");
        assert_eq!(translate_pattern("a+?b", true), "(?:a+)?b");
        assert_eq!(translate_pattern("a{2}*", true), "(?:a{2})*");
        assert_eq!(translate_pattern("(a)*?", true), "(?:(a)*)?");
        assert_eq!(translate_pattern("a**?", true), "(?:(?:a*)*)?");
        // Unchanged: single quantifiers and literal stars.
        assert_eq!(translate_pattern(r"a*b\{2,3\}", false), "a*b{2,3}");
        assert_eq!(translate_pattern(r"^*a\(*b\)", false), r"^\*a(\*b)");
    }

    #[test]
    fn bre_star_or_interval_after_a_quantifier_is_an_error() {
        for p in [
            r"a**",
            r"a\+*",
            r"a\?*",
            r"a\{2\}*",
            r"a*\{2\}",
            r"a\{1\}\{2\}",
        ] {
            assert!(
                translate_pattern_mode(p, false, false, false).is_err(),
                "{p}"
            );
        }
    }

    #[test]
    fn multiline_negated_class_excludes_newline() {
        assert_eq!(
            translate_pattern_mode("[^a]", false, true, false).unwrap(),
            r"[^a\n]"
        );
        assert_eq!(
            translate_pattern_mode(r"[^\xe9]", false, true, false).unwrap(),
            r"[^\n]"
        );
        assert_eq!(
            translate_pattern_mode("[^a]", false, false, false).unwrap(),
            "[^a]"
        );
    }

    #[test]
    fn bracket_double_backslash_is_one_backslash() {
        assert_eq!(translate_pattern(r"[\\n]", false), r"[\\n]");
        assert_eq!(translate_pattern(r"[\\t]", false), r"[\\t]");
        assert_eq!(translate_pattern(r"[\\]", false), r"[\\]");
        assert_eq!(translate_pattern(r"[\\x41]", false), r"[\\x41]");
    }

    #[test]
    fn bre_swaps_group_escapes() {
        assert_eq!(translate_pattern(r"\(a\)", false), "(a)");
        assert_eq!(translate_pattern("(a)", false), r"\(a\)");
    }

    #[test]
    fn bre_swaps_repetition_escapes() {
        assert_eq!(translate_pattern(r"a\+b\?", false), "a+b?");
        assert_eq!(translate_pattern("a+b?", false), r"a\+b\?");
        assert_eq!(translate_pattern(r"a\{2,3\}", false), "a{2,3}");
        assert_eq!(translate_pattern("a{2}", false), r"a\{2\}");
    }

    #[test]
    fn bre_alternation() {
        assert_eq!(translate_pattern(r"a\|b", false), "a|b");
        assert_eq!(translate_pattern("a|b", false), r"a\|b");
    }

    #[test]
    fn bre_anchors() {
        assert_eq!(translate_pattern("^a$", false), "^a$");
        assert_eq!(translate_pattern("a^b", false), r"a\^b");
        assert_eq!(translate_pattern("a$b", false), r"a\$b");
        assert_eq!(translate_pattern(r"\(^a$\)", false), "(^a$)");
    }

    #[test]
    fn bre_leading_star_is_literal() {
        assert_eq!(translate_pattern("*a", false), r"\*a");
        assert_eq!(translate_pattern("a*", false), "a*");
        assert_eq!(translate_pattern(r"\(*\)", false), r"(\*)");
    }

    #[test]
    fn ere_passthrough() {
        assert_eq!(translate_pattern("(a|b)+c?", true), "(a|b)+c?");
        assert_eq!(translate_pattern("a{2,3}", true), "a{2,3}");
    }

    #[test]
    fn char_escapes_both_modes() {
        assert_eq!(translate_pattern(r"\x41", false), "A");
        assert_eq!(translate_pattern(r"\o101", false), "A");
        assert_eq!(translate_pattern(r"\d065", false), "A");
        assert_eq!(translate_pattern(r"\x41", true), "A");
        // The character has its usual regex meaning.
        assert_eq!(translate_pattern(r"a\x2a\x28", false), r"a*\(");
    }

    #[test]
    fn digit_class_preserved_without_digits() {
        assert_eq!(translate_pattern(r"\d", false), r"\d");
        assert_eq!(translate_pattern(r"\w\s", true), r"\w\s");
    }

    #[test]
    fn bracket_expression_verbatim() {
        assert_eq!(translate_pattern("[a+?(]", false), "[a+?(]");
        assert_eq!(translate_pattern("[^]a]", false), r"[^\]a]");
        assert_eq!(translate_pattern("[[:digit:]+]", false), "[0-9+]");
    }

    #[test]
    fn bracket_backslash_before_closing_is_literal() {
        // GNU: `[\]` is a class holding a literal backslash; the `]`
        // still closes it. The regex crate would read `\]` as an
        // escaped bracket, so the backslash must be doubled.
        assert_eq!(translate_pattern(r"[\]", false), r"[\\]");
        assert_eq!(translate_pattern(r"[a\]b", false), r"[a\\]b");
        // Other in-class escapes pass through (regex handles \n, \t…)
        assert_eq!(translate_pattern(r"[\n\t]", false), r"[\n\t]");
    }
    #[test]
    fn bracket_escapes_regex_crate_syntax() {
        assert_eq!(translate_pattern("[[]", false), r"[\[]");
        assert_eq!(translate_pattern("[a&&b]", false), r"[a\&\&b]");
        assert_eq!(translate_pattern("[~]", false), r"[\~]");
        assert_eq!(translate_pattern("[!--]", false), r"[!-\-]");
        assert_eq!(translate_pattern(r"[\d]", false), "[d]");
        // GNU reads `\c]` as a control character, leaving the class open.
        assert_eq!(
            translate_pattern_mode(r"[\c]", false, false, false).unwrap_err(),
            "Unmatched [, [^, [:, [., or [="
        );
        // A lone `[` (from an escaped `[` delimiter) is the same error.
        assert!(translate_pattern_mode("[", false, false, false).is_err());
        assert!(translate_pattern_mode("a[", true, false, false).is_err());
        assert_eq!(translate_pattern(r"[\x]", false), "[x]");
        assert_eq!(translate_pattern("[[.a.]]", false), "[a]");
        assert_eq!(translate_pattern("[[=-=]]", false), r"[\-]");
    }

    #[test]
    fn bracket_char_escapes_and_raw_bytes() {
        assert_eq!(translate_pattern(r"[\x41]", false), "[A]");
        assert_eq!(translate_pattern(r"[\xff]", false), r"[^\x00-\x{10FFFF}]");
        assert_eq!(translate_pattern(r"[\xc3\xa9]", false), "[é]");
        assert_eq!(translate_pattern(r"[\cA]", false), "[\u{1}]");
    }

    #[test]
    fn gnu_anchor_and_word_escapes() {
        assert_eq!(translate_pattern(r"\`a\'", false), r"\Aa\z");
        assert_eq!(translate_pattern(r"\<a\>", false), r"\b{start}a\b{end}");
        assert_eq!(translate_pattern(r"\q\A", false), "qA");
        assert_eq!(translate_pattern(r"\xff", false), r"(?-u:\xFF)");
    }

    #[test]
    fn bre_repetition_without_an_atom_is_literal() {
        assert_eq!(translate_pattern(r"\+a", false), r"\+a");
        assert_eq!(translate_pattern(r"a\{1,\}", false), "a{1,}");
    }

    #[test]
    fn bracket_ranges_and_dashes_match_gnu() {
        // GNU sed 4.9 (C locale, where ranges go by code point).
        assert_eq!(translate_pattern("[--@]", false), r"[\--@]");
        assert_eq!(translate_pattern("[!--]", false), r"[!-\-]");
        assert_eq!(translate_pattern("[--]", false), r"[\-\-]");
        assert_eq!(translate_pattern("[a-]", false), r"[a\-]");
        assert_eq!(translate_pattern("[a-c-]", false), r"[a-c\-]");
        assert_eq!(translate_pattern("[[.-.]-0]", false), r"[\--0]");
        for p in [
            "[a--]",
            "[]--]",
            "[z-a]",
            "[a-c-e]",
            "[--a-c]",
            "[[:alpha:]-z]",
            "[[=a=]-z]",
        ] {
            assert_eq!(
                translate_pattern_mode(p, false, false, false).unwrap_err(),
                "Invalid range end",
                "{p}"
            );
        }
    }

    #[test]
    fn interval_and_repetition_errors_match_gnu() {
        let err = |p: &str, ere: bool| translate_pattern_mode(p, ere, false, false).unwrap_err();
        // Nothing to repeat (GNU sed 4.9 messages).
        for p in [r"\{1\}", r"^\{1\}"] {
            assert_eq!(err(p, false), "Invalid preceding regular expression", "{p}");
        }
        for p in [
            "^*", "*a", "a|*b", "(*a)", "^+", "$*", "^?a", r"x\<*", r"\b+", "{", "^{1}",
        ] {
            assert_eq!(err(p, true), "Invalid preceding regular expression", "{p}");
        }
        // Malformed intervals.
        assert_eq!(err(r"a\{1", false), r"Unmatched \{");
        assert_eq!(err("a{", true), r"Unmatched \{");
        assert_eq!(err("a{x", true), r"Unmatched \{");
        assert_eq!(err("a{1,x}", true), r"Invalid content of \{\}");
        // A trailing `\c` has nothing to control.
        assert_eq!(err(r"a\c", false), "Trailing backslash");
        // BRE keeps a leading `*` literal.
        assert_eq!(translate_pattern(r"^*a\(*b\)", false), r"^\*a(\*b)");
    }

    #[test]
    fn embedded_newline_is_escaped() {
        assert_eq!(translate_pattern("a\nb", false), r"a\nb");
    }

    #[test]
    fn raw_script_bytes() {
        // Outside a bracket a raw byte matches itself; inside one it
        // matches nothing, and can't be a range endpoint (GNU, UTF-8).
        let pattern = crate::raw::decode(b"a\xe9[\xe9]");
        assert_eq!(
            translate_pattern(&pattern, false),
            r"a(?-u:\xE9)[^\x00-\x{10FFFF}]"
        );
        let pattern = crate::raw::decode(b"[a\xe9]");
        assert_eq!(translate_pattern(&pattern, false), "[a]");
        let pattern = crate::raw::decode(b"[\xe9-\xff]");
        assert!(translate_pattern_mode(&pattern, false, false, false).is_err());
    }
}
