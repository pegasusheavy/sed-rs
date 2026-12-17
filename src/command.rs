use crate::bre::{RECURSIVE_CONTROL, parse_control, parse_escape_value};
use crate::error::{Error, Result};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Address {
    /// A specific line number (1-indexed). `0` is only valid as the start
    /// of a `0,/regex/` range (GNU extension).
    Line(usize),
    /// The last line of input
    Last,
    /// Lines matching a regex pattern. An empty `pattern` reuses the last
    /// regex that was matched, as POSIX requires.
    Regex {
        pattern: String,
        /// `I` flag (GNU extension): match case-insensitively.
        case_insensitive: bool,
        /// `M` flag (GNU extension): `^` and `$` also match at embedded
        /// newlines.
        multiline: bool,
    },
    /// GNU extension: first~step (every step-th line starting at first)
    Step { first: usize, step: usize },
    /// GNU extension, end of a range only: `addr1,+N` ends N lines after
    /// the line that started the range.
    Following(usize),
    /// GNU extension, end of a range only: `addr1,~N` ends at the next line
    /// whose number is a multiple of N.
    MultipleOf(usize),
}

#[derive(Debug, Clone)]
pub enum AddressRange {
    /// No address — matches every line
    None,
    /// Single address, optionally negated
    Single { addr: Address, negated: bool },
    /// Range of two addresses (inclusive), optionally negated
    Range {
        start: Address,
        end: Address,
        negated: bool,
    },
}

#[derive(Debug, Clone)]
pub struct SubstituteCmd {
    /// The regex. Empty means "the last regex used", as POSIX requires.
    pub pattern: String,
    pub replacement: String,
    pub global: bool,
    pub print: bool,
    pub nth: Option<usize>,
    pub case_insensitive: bool,
    /// `M` flag (GNU extension): `^`/`$` also match at embedded newlines.
    pub multiline: bool,
    /// `e` flag (GNU extension): run the result as a shell command and
    /// replace the pattern space with its output.
    pub execute: bool,
    /// `p` came before `e` (`s///pe`): GNU prints the pattern space before
    /// running it, rather than the command's output.
    pub print_before_execute: bool,
    pub write_file: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Command {
    // -- Substitution & Transliteration --
    Substitute(SubstituteCmd),
    /// `y`: each character of `from`, as its bytes, becomes the one at the
    /// same place in `to`.
    Transliterate {
        from: Vec<Vec<u8>>,
        to: Vec<Vec<u8>>,
    },

    // -- Output --
    Print,
    PrintFirstLine,
    PrintLineNumber,
    /// `l [N]`: print the pattern space unambiguously, wrapping at N
    /// columns (`None` uses the `-l` default, `Some(0)` never wraps).
    List(Option<usize>),

    // -- Deletion --
    Delete,
    DeleteFirstLine,

    // -- Input --
    Next,
    NextAppend,

    // -- Hold space --
    HoldReplace,
    HoldAppend,
    GetReplace,
    GetAppend,
    Exchange,

    // -- Text insertion --
    // The text has its escapes decoded and, unless it is empty, ends with
    // a newline.
    Append(String),
    Insert(String),
    Change(String),

    // -- Branching --
    Label(String),
    Branch(Option<String>),
    BranchIfSub(Option<String>),
    BranchIfNotSub(Option<String>),

    // -- I/O --
    ReadFile(String),
    /// GNU extension: read one line per cycle from a file (`R`)
    ReadLine(String),
    WriteFile(String),
    WriteFirstLine(String),
    /// GNU extension: print the current input file name (`F`)
    PrintFileName,
    /// GNU extension: execute a shell command (`e`).
    /// `None` runs the pattern space and replaces it with the output;
    /// `Some(cmd)` runs `cmd` and sends its output to the stream.
    Execute(Option<String>),

    // -- Control --
    Quit(Option<i32>),
    QuitNoprint(Option<i32>),
    ClearPattern,
    Noop,

    // -- Grouping --
    Block(Vec<SedCommand>),
}

#[derive(Debug, Clone)]
pub struct SedCommand {
    pub address: AddressRange,
    pub command: Command,
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

/// Parse a sed script.
pub fn parse(script: &str) -> Result<Vec<SedCommand>> {
    Script::new(script).parse()
}

/// The text of a sed script, with what the parser must know about it beyond
/// the text: bytes that aren't UTF-8, and where the pieces it was joined
/// from end. [`Options::script_and_files`](crate::Options::script_and_files)
/// makes one from the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    /// Decoded as `raw.rs` describes.
    text: String,
    chunk_ends: Vec<usize>,
}

impl Script {
    /// A script in one piece.
    pub fn new(text: &str) -> Self {
        Self::from_chunks(crate::raw::decode(text.as_bytes()), Vec::new())
    }

    /// A decoded script and its `chunk_ends` (see [`parse_chunks`]).
    pub(crate) fn from_chunks(text: String, chunk_ends: Vec<usize>) -> Self {
        Self { text, chunk_ends }
    }

    /// Parse the script into commands.
    pub fn parse(&self) -> Result<Vec<SedCommand>> {
        parse_chunks(&self.text, &self.chunk_ends)
    }

    /// Whether the script asks for `-n` (see [`script_requests_quiet`]).
    pub fn requests_quiet(&self) -> bool {
        script_requests_quiet(&self.text)
    }

    /// The bytes of the script.
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::raw::encode(&self.text)
    }
}

/// Parse a decoded script joined from several pieces (`-e` expressions, the
/// positional script), where `chunk_ends` holds the char index of the
/// newline that ends each piece. GNU sed treats the end of a piece like the
/// end of the script in one place: `a`, `i` or `c` there is an error
/// (`-e a -e p`), while followed by a newline inside a piece it adds an
/// empty line (`1a` newline `p`).
pub(crate) fn parse_chunks(script: &str, chunk_ends: &[usize]) -> Result<Vec<SedCommand>> {
    let mut parser = Parser::new(script);
    parser.chunk_ends = chunk_ends.to_vec();
    parser.parse_script()
}

/// Whether a script asks for `-n` through its first line. POSIX specifies
/// `#n` alone on the first line; GNU sed (and so this crate) accepts any
/// script whose first two characters are `#n`.
pub fn script_requests_quiet(script: &str) -> bool {
    // GNU sed 4.9 goes quiet whenever the script starts with `#n`
    // (`#np` and `#n p` included); the rest of that line is a comment.
    script.starts_with("#n")
}

/// The GNU sed version whose behaviour this crate follows, for `v`.
const GNU_VERSION: &str = "4.9";

/// Whether `version` is newer than [`GNU_VERSION`], compared as GNU sed
/// does (`strverscmp`): byte by byte, except that runs of digits compare as
/// numbers (4.10 is newer than 4.9) unless they start with a zero.
fn is_newer_version(version: &str) -> bool {
    let (a, b) = (version.as_bytes(), GNU_VERSION.as_bytes());
    let Some(at) = (0..a.len()).find(|&i| a.get(i) != b.get(i)) else {
        // Equal, or a prefix of it.
        return false;
    };
    let digits = |s: &[u8]| s.iter().take_while(|c| c.is_ascii_digit()).count();
    let run = at
        - a[..at]
            .iter()
            .rev()
            .take_while(|c| c.is_ascii_digit())
            .count();
    let (len_a, len_b) = (digits(&a[run..]), digits(&b[run..]));
    if len_a > 0 && len_b > 0 && a[run] != b'0' && len_a != len_b {
        return len_a > len_b;
    }
    a[at..] > b[at..]
}

/// Split script text into characters, each as its bytes. Neighbouring bytes
/// that make up a UTF-8 character (`\xc3\xa9`) count as one, and a byte that
/// belongs to none is a character of its own, as in GNU sed.
fn characters(text: &str) -> Vec<Vec<u8>> {
    let bytes = crate::raw::encode(text);
    let mut out = Vec::new();
    for chunk in bytes.utf8_chunks() {
        out.extend(chunk.valid().chars().map(|c| c.to_string().into_bytes()));
        out.extend(chunk.invalid().iter().map(|&b| vec![b]));
    }
    out
}

/// How deep `{` blocks may nest. Blocks are parsed and compiled
/// recursively, and a stack overflow would kill the process.
const MAX_DEPTH: usize = 200;

/// C `isspace` in any locale: what may come before a command.
fn is_c_space(c: char) -> bool {
    matches!(c, ' ' | '\t'..='\r')
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    /// Char indices of the newlines that end script pieces.
    chunk_ends: Vec<usize>,
    /// How many blocks are open.
    depth: usize,
}

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Parse(msg.into()))
}

impl Parser {
    fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
            chunk_ends: Vec::new(),
            depth: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn is_at_end(&self) -> bool {
        self.pos >= self.chars.len()
    }

    /// Consume the next char if it matches `c`, returning true if consumed.
    fn consume_if(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Skip spaces and tabs (but NOT newlines).
    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.advance();
        }
    }

    /// Skip whitespace including newlines, semicolons, and comments.
    fn skip_blanks(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c == ';' || is_c_space(c) => {
                    self.advance();
                }
                Some('#') => self.skip_line(),
                _ => break,
            }
        }
    }

    /// Skip to end of current line.
    fn skip_line(&mut self) {
        while let Some(c) = self.advance() {
            if c == '\n' {
                break;
            }
        }
    }

    /// After a command, only blanks may come before the end of the command:
    /// a newline, `;`, `}`, a `#` comment, or the end of the script.
    fn expect_command_end(&mut self) -> Result<()> {
        self.skip_spaces();
        match self.peek() {
            None | Some('\n' | ';' | '}' | '#') => Ok(()),
            Some(_) => err("extra characters after command"),
        }
    }

    // -- Top-level parsing --

    fn parse_script(&mut self) -> Result<Vec<SedCommand>> {
        let mut commands = Vec::new();
        loop {
            self.skip_blanks();
            if self.is_at_end() {
                break;
            }
            if let Some(cmd) = self.parse_one_command()? {
                commands.push(cmd);
            }
        }
        Ok(commands)
    }

    fn parse_one_command(&mut self) -> Result<Option<SedCommand>> {
        self.skip_blanks();
        if self.is_at_end() {
            return Ok(None);
        }

        // Parse address range
        let bare_negation = self.peek() == Some('!');
        let address = self.parse_address_range()?;
        self.skip_spaces();
        // A bare `!` (GNU) is not an address: `! :a` is accepted.
        let has_address = !matches!(address, AddressRange::None) && !bare_negation;
        // But a `!`, bare or not, must be followed by a command.
        let negated = matches!(
            address,
            AddressRange::Single { negated: true, .. } | AddressRange::Range { negated: true, .. }
        );
        if negated && matches!(self.peek(), None | Some('\n' | ';' | '}')) {
            return err("missing command");
        }
        let is_range = matches!(address, AddressRange::Range { .. });
        // GNU sed rejects an address that isn't followed by a command
        // on the same line, and commands like `:` and `#` that don't
        // accept addresses at all.
        let reject_address =
            |msg: &str| -> Result<()> { if has_address { err(msg) } else { Ok(()) } };
        let one_address = || -> Result<()> {
            if is_range {
                err("command only uses one address")
            } else {
                Ok(())
            }
        };

        let Some(ch) = self.advance() else {
            reject_address("missing command")?;
            return Ok(None);
        };

        let command = match ch {
            '{' => {
                if self.depth == MAX_DEPTH {
                    return err(format!("blocks nested more than {MAX_DEPTH} deep"));
                }
                self.depth += 1;
                let block = self.parse_block()?;
                self.depth -= 1;
                Command::Block(block)
            }
            '}' => {
                // A `}` that closes a block is consumed by parse_block, so
                // one that gets here has no block to close, or has an
                // address in front of it.
                reject_address("missing command")?;
                return err("unexpected `}'");
            }
            's' => self.parse_substitute()?,
            'y' => {
                let cmd = self.parse_transliterate()?;
                self.expect_command_end()?;
                cmd
            }
            'a' => Command::Append(self.parse_text_arg('a')?),
            'i' => Command::Insert(self.parse_text_arg('i')?),
            'c' => Command::Change(self.parse_text_arg('c')?),
            'r' => Command::ReadFile(self.parse_filename_arg()?),
            'w' => Command::WriteFile(self.parse_filename_arg()?),
            'W' => Command::WriteFirstLine(self.parse_filename_arg()?),
            'R' => Command::ReadLine(self.parse_filename_arg()?),
            'e' => {
                self.skip_spaces();
                Command::Execute(match self.peek() {
                    None | Some('\n') => None,
                    // Read like the text of `a`: `\n` is a newline, and a
                    // backslash continues the command on the next line.
                    Some(_) => {
                        let mut text = self.parse_text_arg('e')?;
                        if text.ends_with('\n') {
                            text.pop();
                        }
                        Some(text)
                    }
                })
            }
            // Labels end at blanks, `;` or `}`, and what follows them is the
            // next command (GNU: `:a p` defines `a`, then prints).
            ':' => {
                reject_address(": doesn't want any addresses")?;
                match self.parse_label() {
                    Some(label) => Command::Label(label),
                    None => return err("\":\" lacks a label"),
                }
            }
            'b' => Command::Branch(self.parse_label()),
            't' => Command::BranchIfSub(self.parse_label()),
            'T' => Command::BranchIfNotSub(self.parse_label()),
            // GNU `v [version]` asserts a minimum sed version and enables
            // GNU extensions, which are always on here.
            'v' => {
                if self.parse_label().is_some_and(|v| is_newer_version(&v)) {
                    return err("expected newer version of sed");
                }
                Command::Noop
            }
            '#' => {
                reject_address("comments don't accept any addresses")?;
                self.skip_line();
                Command::Noop
            }
            ';' => {
                reject_address("missing command")?;
                return self.parse_one_command();
            }
            c if is_c_space(c) => {
                reject_address("missing command")?;
                return self.parse_one_command();
            }
            c => {
                let command = match c {
                    'd' => Command::Delete,
                    'D' => Command::DeleteFirstLine,
                    'p' => Command::Print,
                    'P' => Command::PrintFirstLine,
                    '=' => Command::PrintLineNumber,
                    'l' => Command::List(self.parse_optional_number()),
                    'q' => {
                        one_address()?;
                        Command::Quit(self.parse_exit_code())
                    }
                    'Q' => {
                        one_address()?;
                        Command::QuitNoprint(self.parse_exit_code())
                    }
                    'h' => Command::HoldReplace,
                    'H' => Command::HoldAppend,
                    'g' => Command::GetReplace,
                    'G' => Command::GetAppend,
                    'x' => Command::Exchange,
                    'n' => Command::Next,
                    'N' => Command::NextAppend,
                    'z' => Command::ClearPattern,
                    'F' => Command::PrintFileName,
                    c => return err(format!("unknown command: `{c}'")),
                };
                self.expect_command_end()?;
                command
            }
        };

        Ok(Some(SedCommand { address, command }))
    }

    // -- Address parsing --

    fn parse_address_range(&mut self) -> Result<AddressRange> {
        let Some(addr1) = self.parse_address()? else {
            // GNU accepts `!` with no address: the negation of "every line",
            // so the command never runs.
            if self.parse_negation()? {
                return Ok(AddressRange::Single {
                    addr: Address::Step { first: 1, step: 1 },
                    negated: true,
                });
            }
            return Ok(AddressRange::None);
        };

        self.skip_spaces();

        let range = if self.consume_if(',') {
            self.skip_spaces();
            let addr2 = if self.consume_if('+') {
                Address::Following(self.parse_address_number())
            } else if self.consume_if('~') {
                Address::MultipleOf(self.parse_address_number())
            } else {
                self.parse_address()?
                    .ok_or_else(|| Error::Parse("unexpected `,'".into()))?
            };
            // `0` starts a range only when a regex ends it (`0,/re/`), so
            // the regex can match on the very first line.
            if matches!(addr1, Address::Line(0)) && !matches!(addr2, Address::Regex { .. }) {
                return err("invalid usage of line address 0");
            }
            self.skip_spaces();
            AddressRange::Range {
                start: addr1,
                end: addr2,
                negated: self.parse_negation()?,
            }
        } else {
            let negated = self.parse_negation()?;
            // `0rFILE` (GNU) puts the file before the first line. No other
            // command takes a line 0.
            if matches!(addr1, Address::Line(0)) {
                self.skip_spaces();
                if negated || self.peek() != Some('r') {
                    return err("invalid usage of line address 0");
                }
            }
            AddressRange::Single {
                addr: addr1,
                negated,
            }
        };
        Ok(range)
    }

    fn parse_negation(&mut self) -> Result<bool> {
        if !self.consume_if('!') {
            return Ok(false);
        }
        self.skip_spaces();
        if self.peek() == Some('!') {
            return err("multiple `!'s");
        }
        Ok(true)
    }

    fn parse_address(&mut self) -> Result<Option<Address>> {
        match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let n = self.parse_number();
                if self.consume_if('~') {
                    // `N~0` is line N, with the same rules for line 0 (GNU).
                    Ok(Some(match self.parse_address_number() {
                        0 => Address::Line(n),
                        step => Address::Step { first: n, step },
                    }))
                } else {
                    Ok(Some(Address::Line(n)))
                }
            }
            Some('$') => {
                self.advance();
                Ok(Some(Address::Last))
            }
            Some('/') => {
                self.advance();
                let pattern = self.parse_regex_delimited('/', "unterminated address regex")?;
                Ok(Some(self.parse_regex_address_flags(pattern)))
            }
            Some('\\') => {
                self.advance();
                let delim = match self.advance() {
                    None | Some('\n' | '\\') => return err("unexpected end of address regex"),
                    Some(d) => d,
                };
                let pattern = self.parse_regex_delimited(delim, "unterminated address regex")?;
                Ok(Some(self.parse_regex_address_flags(pattern)))
            }
            _ => Ok(None),
        }
    }

    /// The `I` and `M` flags that may follow an address regex.
    fn parse_regex_address_flags(&mut self, pattern: String) -> Address {
        let mut case_insensitive = false;
        let mut multiline = false;
        loop {
            // GNU allows blanks before each flag (`/a/ I p`); no command is
            // named `I` or `M`, so this reads nothing else.
            while matches!(self.peek(), Some(' ' | '\t')) {
                self.advance();
            }
            match self.peek() {
                Some('I') => case_insensitive = true,
                Some('M') => multiline = true,
                _ => break,
            }
            self.advance();
        }
        Address::Regex {
            pattern,
            case_insensitive,
            multiline,
        }
    }

    fn parse_number(&mut self) -> usize {
        let mut n: usize = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                n = n
                    .saturating_mul(10)
                    .saturating_add((c as u8 - b'0') as usize);
                self.advance();
            } else {
                break;
            }
        }
        n
    }

    /// The number after `~` or `+` in an address: blanks may come first, and
    /// no number at all is 0 (GNU).
    fn parse_address_number(&mut self) -> usize {
        self.skip_spaces();
        self.parse_number()
    }

    fn parse_optional_number(&mut self) -> Option<usize> {
        self.skip_spaces();
        if self.peek().is_some_and(|c| c.is_ascii_digit()) {
            Some(self.parse_number())
        } else {
            None
        }
    }

    /// An exit code is truncated to a C `int`, as GNU sed does: `Q
    /// 4294967297` exits 1, and a number too large for any type exits 255.
    fn parse_exit_code(&mut self) -> Option<i32> {
        self.parse_optional_number()
            .map(|n| u64::try_from(n).unwrap_or(u64::MAX) as u32 as i32)
    }

    // -- Delimited content parsing --

    /// Parse content between matching delimiters for regexes — `s` patterns
    /// and address patterns — handling backslash escapes.
    ///
    /// Escapes are read the way GNU sed reads them: `\n` and a backslash
    /// before a newline become a newline, `\<delim>` becomes the delimiter
    /// character itself (with whatever meaning it has unescaped, so
    /// `s|a\|b|X|` matches the literal `a|b`), and every other escape stays
    /// verbatim for the regex translator downstream.
    ///
    /// Bracket expressions are honoured the way POSIX and GNU sed read them:
    /// inside `[...]` the delimiter is an ordinary member and does not end the
    /// pattern, so `s|a[/]b|X|g` and `/[0-9A-Za-z./§-]/` keep their delimiter
    /// where the author put it. A `]` first in the class (after an optional
    /// `^`) is a member, and `[:name:]`, `[[.x.]]` and `[[=x=]]` are consumed
    /// as units so their closing `]` cannot close the class early. Backslash
    /// is an ordinary character inside a class (POSIX rule) but escapes the
    /// delimiter outside one.
    ///
    /// An unescaped newline ends the command, so it is an error here.
    fn parse_regex_delimited(&mut self, delim: char, unterminated: &str) -> Result<String> {
        let mut s = String::new();
        let mut in_class = false;
        // True directly after `[` and after a leading `^`: a `]` there is a
        // member of the class, not its end.
        let mut at_class_start = false;
        // True directly after `[` only: just one `^` there negates.
        let mut negation_allowed = false;
        loop {
            match self.advance() {
                None | Some('\n') => return err(unterminated),
                // Outside a class the delimiter closes the pattern; inside a
                // class it is an ordinary member (POSIX/GNU).
                Some(c) if c == delim && !in_class => return Ok(s),
                Some('\\') if !in_class && self.at_piece_end() => return err(unterminated),
                Some('\\') if !in_class => match self.advance() {
                    None => return err(unterminated),
                    // An escaped delimiter is literal, even `n` (GNU).
                    Some(c) if c == delim => s.push(c),
                    Some('n' | '\n') => s.push('\n'),
                    // The `\n` here would otherwise be read as a newline
                    // first, which `\c` accepts.
                    Some('c') if self.looking_at("\\n") => return err(RECURSIVE_CONTROL),
                    Some(c) => {
                        s.push('\\');
                        s.push(c);
                    }
                },
                Some('[') if !in_class => {
                    in_class = true;
                    at_class_start = true;
                    negation_allowed = true;
                    s.push('[');
                    continue;
                }
                Some('[') if in_class && matches!(self.peek(), Some(':' | '.' | '=')) => {
                    // POSIX class, collating symbol or equivalence class: one
                    // unit whose interior may contain the delimiter and whose
                    // closing `]` must not close the class.
                    let sep = self.advance().expect("peeked above");
                    s.push('[');
                    s.push(sep);
                    loop {
                        match self.advance() {
                            None | Some('\n') => return err(unterminated),
                            Some(c) if c == sep => {
                                s.push(c);
                                if self.peek() == Some(']') {
                                    s.push(']');
                                    self.advance();
                                    break;
                                }
                            }
                            Some(c) => s.push(c),
                        }
                    }
                    at_class_start = false;
                }
                // A `]` closes the class unless it comes first in it.
                Some(']') if in_class && !at_class_start => {
                    in_class = false;
                    s.push(']');
                }
                Some('^') if in_class && negation_allowed => {
                    // Negation: leaves the class "at start" for a following
                    // `]`. A second `^` (`[^^]`) is a member.
                    s.push('^');
                }
                Some(c) => {
                    if in_class {
                        at_class_start = false;
                    }
                    s.push(c);
                }
            }
            negation_allowed = false;
        }
    }

    /// Parse one side of a `y///` transliteration between matching
    /// delimiters. `y` has no bracket expressions: `[` is an ordinary
    /// character and the delimiter closes the side even where brackets look
    /// unbalanced, which is how GNU sed reads it too. `\\` is a backslash,
    /// `\<delim>` the delimiter, `\n` a newline, and the other GNU character
    /// escapes (`\t`, `\xHH`, ...) are decoded; any other escaped character
    /// stands for itself.
    fn parse_transliterate_side(&mut self, delim: char) -> Result<Vec<Vec<u8>>> {
        // Find the end first: the delimiter ends the side even after a `\c`,
        // and an escaped one or an escaped newline is just that character.
        let mut side = Vec::new();
        loop {
            match self.advance() {
                None | Some('\n') => return err("unterminated `y' command"),
                Some(c) if c == delim => break,
                Some('\\') if self.at_piece_end() => return err("unterminated `y' command"),
                Some('\\') => match self.advance() {
                    None => return err("unterminated `y' command"),
                    Some(c) if c == delim || c == '\n' => side.push(c),
                    Some(c) => side.extend(['\\', c]),
                },
                Some(c) => side.push(c),
            }
        }
        let mut s = String::new();
        let mut i = 0;
        while i < side.len() {
            let c = side[i];
            i += 1;
            match side.get(i) {
                Some(&escaped) if c == '\\' => {
                    i += 1;
                    // A `\c` with nothing after it is nothing (GNU).
                    if escaped != 'c' || i < side.len() {
                        s.push(decode_char_escape(&side, &mut i, escaped)?);
                    }
                }
                _ => s.push(c),
            }
        }
        Ok(characters(&s))
    }

    /// Whether the backslash of a `\c\` about to be read is the last
    /// character of its line.
    fn control_ends_line(&self) -> bool {
        matches!(self.chars.get(self.pos + 1), None | Some('\n'))
    }

    /// Whether the unread script starts with `text`.
    fn looking_at(&self, text: &str) -> bool {
        self.chars[self.pos..]
            .iter()
            .copied()
            .take(text.chars().count())
            .eq(text.chars())
    }

    /// Whether the next char is the newline that ends a script piece.
    fn at_piece_end(&self) -> bool {
        self.peek() == Some('\n') && self.chunk_ends.contains(&self.pos)
    }

    /// Parse content between delimiters for s/// replacement strings.
    ///
    /// As in GNU sed, a backslash before a newline or before the delimiter
    /// is dropped (except `\&` when `&` is the delimiter, which stays a
    /// literal ampersand); other escapes stay for [`compile_replacement`]
    /// to decode. An unescaped newline is an error.
    ///
    /// [`compile_replacement`]: crate::engine
    fn parse_replacement_delimited(&mut self, delim: char) -> Result<String> {
        let mut s = String::new();
        loop {
            match self.advance() {
                None | Some('\n') => return err("unterminated `s' command"),
                Some(c) if c == delim => return Ok(s),
                // A backslash ending an -e piece doesn't continue the
                // replacement into the next one (GNU).
                Some('\\') if self.at_piece_end() => return err("unterminated `s' command"),
                Some('\\') => match self.advance() {
                    None => return err("unterminated `s' command"),
                    Some('\n') => s.push('\n'),
                    Some(c) if c == delim && c != '&' => s.push(c),
                    Some(c) => {
                        s.push('\\');
                        s.push(c);
                    }
                },
                Some(c) => s.push(c),
            }
        }
    }

    // -- Command-specific parsing --

    fn parse_substitute(&mut self) -> Result<Command> {
        let delim = match self.advance() {
            None | Some('\n' | '\\') => return err("unterminated `s' command"),
            Some(d) => d,
        };
        let pattern = self.parse_regex_delimited(delim, "unterminated `s' command")?;
        let replacement = self.parse_replacement_delimited(delim)?;

        let mut global = false;
        let mut print = false;
        let mut nth: Option<usize> = None;
        let mut case_insensitive = false;
        let mut multiline = false;
        let mut execute = false;
        let mut print_before_execute = false;
        let mut write_file = None;

        loop {
            match self.peek() {
                Some('g') => {
                    if global {
                        return err("multiple `g' options to `s' command");
                    }
                    global = true;
                }
                Some('p') => {
                    if print {
                        return err("multiple `p' options to `s' command");
                    }
                    print = true;
                    print_before_execute = !execute;
                }
                Some('i' | 'I') => case_insensitive = true,
                Some('m' | 'M') => multiline = true,
                Some('e') => execute = true,
                Some('w') => {
                    self.advance();
                    write_file = Some(self.parse_filename_arg()?);
                    break;
                }
                Some(c) if c.is_ascii_digit() => {
                    if nth.is_some() {
                        return err("multiple number options to `s' command");
                    }
                    let n = self.parse_number();
                    if n == 0 {
                        return err("number option to `s' command may not be zero");
                    }
                    nth = Some(n);
                    continue;
                }
                // GNU ends the flags at a CRLF line end (but not at the end
                // of an `-e` piece, and for no other command).
                Some('\r') if self.looking_at("\r\n") => {
                    self.advance();
                    if self.at_piece_end() {
                        return err("unknown option to `s'");
                    }
                    break;
                }
                // GNU allows blanks between flags (`s/a/b/g p`).
                Some(' ' | '\t') => {}
                _ => {
                    if !matches!(self.peek(), None | Some('\n' | ';' | '}' | '#')) {
                        return err("unknown option to `s'");
                    }
                    break;
                }
            }
            self.advance();
        }

        Ok(Command::Substitute(SubstituteCmd {
            pattern,
            replacement,
            global,
            print,
            nth,
            case_insensitive,
            multiline,
            execute,
            print_before_execute: print && print_before_execute && execute,
            write_file,
        }))
    }

    fn parse_transliterate(&mut self) -> Result<Command> {
        let delim = match self.advance() {
            None | Some('\n' | '\\') => return err("unterminated `y' command"),
            Some(d) => d,
        };
        let from = self.parse_transliterate_side(delim)?;
        let to = self.parse_transliterate_side(delim)?;

        if from.len() != to.len() {
            return err(format!(
                "strings for `y' command are different lengths ({} vs {})",
                from.len(),
                to.len()
            ));
        }

        Ok(Command::Transliterate { from, to })
    }

    /// Parse the text argument of `a`, `i` and `c`, or the command of `e`.
    ///
    /// Two forms, as in GNU sed:
    ///
    /// ```text
    ///   a\           text on the following lines; a backslash before a
    ///   text\        newline continues it onto the next line
    ///   more
    ///   a text       one-liner (GNU extension): leading blanks are skipped
    ///   a\text       one-liner with the blanks kept: "a\   x" gives "   x"
    /// ```
    ///
    /// In the text, a backslash before any other character is removed (GNU
    /// also decodes `\t`, `\n` and the other character escapes there).
    /// The text ends at an unescaped newline. Unless it is empty (`$a\` at
    /// the end of a script), it is returned with a trailing newline.
    fn parse_text_arg(&mut self, command: char) -> Result<String> {
        self.skip_spaces();
        let mut starts_inline = false;
        match self.peek() {
            None => return err("expected \\ after `a', `c' or `i'"),
            Some('\n') if self.chunk_ends.contains(&self.pos) => {
                return err("expected \\ after `a', `c' or `i'");
            }
            // GNU: a newline right after the command is an empty line of
            // text, and the next line is the next command.
            Some('\n') => {
                self.advance();
                return Ok("\n".into());
            }
            Some('\\') => {
                self.advance();
                if self.peek() == Some('\n') {
                    self.advance();
                } else {
                    starts_inline = true;
                }
            }
            Some(_) => {}
        }

        // GNU sed first finds where the text ends (at a newline without a
        // backslash before it) and decodes the escapes after that. The first
        // character of `a\text` is taken as it is, so in `a\\` + newline the
        // newline ends the text, and is then escaped by the backslash.
        let mut end = self.pos + usize::from(starts_inline);
        while let Some(&c) = self.chars.get(end) {
            match c {
                '\n' => break,
                '\\' => end += 2,
                _ => end += 1,
            }
        }
        let end = end.min(self.chars.len());

        let mut text = String::new();
        loop {
            if self.pos > end {
                // An escape took the newline that ended the text.
                return Ok(text);
            }
            if self.pos == end {
                if self.advance().is_some() {
                    text.push('\n');
                }
                break;
            }
            match self.advance() {
                None => break,
                Some('\\') => match self.advance() {
                    None => break,
                    Some('\n') => text.push('\n'),
                    Some('c') if self.peek() == Some('\\') && self.control_ends_line() => {
                        self.advance();
                        let ends_piece = self.peek().is_none() || self.at_piece_end();
                        if !ends_piece {
                            return err(RECURSIVE_CONTROL);
                        }
                        self.advance();
                        // GNU: `\c\` ending the script stays as it is, and
                        // before another `-e` it is control-newline.
                        text.push_str(if self.peek().is_none() { "\\c" } else { "J" });
                    }
                    // GNU: a `\c` that ends the text is nothing, except for
                    // `a`, where it takes the newline (control-newline).
                    Some('c') if command != 'a' && self.pos == end => {}
                    Some(c) => {
                        let ch = decode_char_escape(&self.chars, &mut self.pos, c)?;
                        text.push(ch);
                    }
                },
                Some(c) => text.push(c),
            }
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        Ok(text)
    }

    /// Parse a label (of `:`, `b`, `t`, `T`, or the version of `v`): it ends
    /// at a space, tab, newline, `;`, `}` or `#`. For a branch, no label means "branch
    /// to the end of the script".
    fn parse_label(&mut self) -> Option<String> {
        self.skip_spaces();
        let mut label = String::new();
        while let Some(c) = self.peek() {
            // A `#` starts a comment, as in GNU (`bx#c`, `:x#c`).
            if matches!(c, ' ' | '\t' | '\n' | ';' | '}' | '#') {
                break;
            }
            label.push(c);
            self.advance();
        }
        if label.is_empty() { None } else { Some(label) }
    }

    /// Parse the filename of `r`, `R`, `w`, `W` and the `w` flag of `s`.
    /// As in POSIX and GNU sed it is the rest of the line, `;` and all.
    fn parse_filename_arg(&mut self) -> Result<String> {
        self.skip_spaces();
        let mut filename = String::new();
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            filename.push(c);
            self.advance();
        }
        if filename.is_empty() {
            return err("missing filename in r/R/w/W commands");
        }
        Ok(filename)
    }

    /// Parse a { ... } block of commands.
    fn parse_block(&mut self) -> Result<Vec<SedCommand>> {
        let mut commands = Vec::new();
        loop {
            self.skip_blanks();
            if self.is_at_end() {
                return err("unmatched `{'");
            }
            if self.peek() == Some('}') {
                self.advance();
                // Like any other command, `}` must end the command.
                self.expect_command_end()?;
                break;
            }
            if let Some(cmd) = self.parse_one_command()? {
                commands.push(cmd);
            }
        }
        Ok(commands)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Decode the character `c` after a backslash in text that is not a regex,
/// with `*i` just after it: GNU's `\a \f \n \r \t \v`, `\cX`, `\dNNN`,
/// `\oNNN` and `\xHH`; any other character stands for itself (so `\\` is a
/// backslash).
fn decode_char_escape(chars: &[char], i: &mut usize, c: char) -> Result<char> {
    let mut after = *i;
    let value = match c {
        'a' => return Ok('\x07'),
        'f' => return Ok('\x0C'),
        'n' => return Ok('\n'),
        'r' => return Ok('\r'),
        't' => return Ok('\t'),
        'v' => return Ok('\x0B'),
        'c' => parse_control(chars, &mut after).map_err(Error::Parse)?,
        'x' | 'o' | 'd' => parse_escape_value(c, chars, &mut after),
        _ => None,
    };
    Ok(match value {
        Some(v) => {
            *i = after;
            // Values up to 0xFF are bytes, as in GNU sed.
            match u8::try_from(v) {
                Ok(b) if b >= 0x80 => crate::raw::raw_char(b),
                _ => char::from_u32(v).unwrap_or(c),
            }
        }
        None => c,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_simple_substitute() {
        let cmds = parse("s/foo/bar/g").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Substitute(s) => {
                assert_eq!(s.pattern, "foo");
                assert_eq!(s.replacement, "bar");
                assert!(s.global);
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn parse_substitute_custom_delim() {
        let cmds = parse("s|foo|bar|").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Substitute(s) => {
                assert_eq!(s.pattern, "foo");
                assert_eq!(s.replacement, "bar");
                assert!(!s.global);
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn delimiter_inside_bracket_class_is_a_member() {
        // POSIX/GNU: a raw delimiter inside [...] does not close the pattern.
        let cmds = parse("s|a[/]b|X|g").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Substitute(s) => {
                assert_eq!(s.pattern, "a[/]b");
                assert_eq!(s.replacement, "X");
                assert!(s.global);
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn delimiter_inside_negated_class_is_a_member() {
        let cmds = parse("s/[^/ ]*/X/g").unwrap();
        match &cmds[0].command {
            Command::Substitute(s) => {
                assert_eq!(s.pattern, "[^/ ]*");
                assert_eq!(s.replacement, "X");
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn classes_with_delimiters_and_unicode_members() {
        // The bsed bug report's expression: `/` inside two classes, the
        // second one also carrying `.`, `-` and `§`.
        let cmds = parse("s/, impl doc [§0-9][0-9A-Za-z./§-]*//g").unwrap();
        match &cmds[0].command {
            Command::Substitute(s) => {
                assert_eq!(s.pattern, ", impl doc [§0-9][0-9A-Za-z./§-]*");
                assert_eq!(s.replacement, "");
                assert!(s.global);
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn posix_class_interior_does_not_close_the_class() {
        // `]` ends [:digit:], not the class; the delimiter after it is a member.
        let cmds = parse("s/[[:digit:]/]/Q/g").unwrap();
        match &cmds[0].command {
            Command::Substitute(s) => {
                assert_eq!(s.pattern, "[[:digit:]/]");
                assert_eq!(s.replacement, "Q");
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn closing_bracket_first_is_a_member() {
        // `]` first in the class (here after `^`) is a literal member.
        let cmds = parse("s/[^]/]/X/").unwrap();
        match &cmds[0].command {
            Command::Substitute(s) => assert_eq!(s.pattern, "[^]/]"),
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn collating_symbol_is_one_unit() {
        let cmds = parse("s/[[.a.]]/X/").unwrap();
        match &cmds[0].command {
            Command::Substitute(s) => assert_eq!(s.pattern, "[[.a.]]"),
            other => panic!("expected Substitute, got {other:?}"),
        }
    }

    #[test]
    fn delimiter_inside_address_class() {
        let cmds = parse("/[a/]/d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Single {
                addr: Address::Regex { pattern: re, .. },
                negated: false,
            } => assert_eq!(re, "[a/]"),
            other => panic!("unexpected address: {other:?}"),
        }
        match &cmds[0].command {
            Command::Delete => {}
            other => panic!("expected Delete, got {other:?}"),
        }
    }

    #[test]
    fn unterminated_class_is_an_error() {
        // Without a closing `]` the class (and with it the pattern) never
        // ends — GNU sed rejects this script too.
        assert!(parse("s/[abc/x/").is_err());
    }

    #[test]
    fn parse_address_line() {
        let cmds = parse("3d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Single {
                addr: Address::Line(3),
                negated: false,
            } => {}
            other => panic!("unexpected address: {other:?}"),
        }
    }

    #[test]
    fn parse_address_range_lines() {
        let cmds = parse("1,10d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Range {
                start: Address::Line(1),
                end: Address::Line(10),
                negated: false,
            } => {}
            other => panic!("unexpected address: {other:?}"),
        }
    }

    #[test]
    fn parse_address_regex() {
        let cmds = parse("/^foo/d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Single {
                addr: Address::Regex { pattern: re, .. },
                negated: false,
            } => assert_eq!(re, "^foo"),
            other => panic!("unexpected address: {other:?}"),
        }
    }

    #[test]
    fn parse_negated() {
        let cmds = parse("/foo/!d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Single {
                addr: Address::Regex { .. },
                negated: true,
            } => {}
            other => panic!("unexpected address: {other:?}"),
        }
    }

    #[test]
    fn parse_multiple_commands() {
        let cmds = parse("s/a/b/; s/c/d/").unwrap();
        assert_eq!(cmds.len(), 2);
    }

    #[test]
    fn parse_block() {
        let cmds = parse("/foo/ { s/a/b/; s/c/d/ }").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Block(block) => assert_eq!(block.len(), 2),
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn parse_transliterate() {
        let cmds = parse("y/abc/xyz/").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Transliterate { from, to } => {
                assert_eq!(from, &[b"a", b"b", b"c"]);
                assert_eq!(to, &[b"x", b"y", b"z"]);
            }
            other => panic!("expected Transliterate, got {other:?}"),
        }
    }

    #[test]
    fn transliterate_has_no_bracket_expressions() {
        // GNU: `[` is an ordinary character to `y` — the delimiter closes
        // the side even where brackets look unbalanced.
        let cmds = parse("y/[/x/").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Transliterate { from, to } => {
                assert_eq!(from, &[b"["]);
                assert_eq!(to, &[b"x"]);
            }
            other => panic!("expected Transliterate, got {other:?}"),
        }
    }

    #[test]
    fn parse_labels_and_branches() {
        let cmds = parse(":loop\ns/foo/bar/\nt loop").unwrap();
        assert_eq!(cmds.len(), 3);
        match &cmds[0].command {
            Command::Label(l) => assert_eq!(l, "loop"),
            other => panic!("expected Label, got {other:?}"),
        }
        match &cmds[2].command {
            Command::BranchIfSub(Some(l)) => assert_eq!(l, "loop"),
            other => panic!("expected BranchIfSub, got {other:?}"),
        }
    }

    #[test]
    fn parse_append_text() {
        let cmds = parse("a hello world").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].command {
            Command::Append(t) => assert_eq!(t, "hello world\n"),
            other => panic!("expected Append, got {other:?}"),
        }
    }

    /// The text of `a`/`i`/`c` is literal after a backslash, so whitespace
    /// there is content and has to survive. Without one it is the GNU one-line
    /// form, where the whole run of whitespace separates and is dropped.
    #[test]
    fn text_arg_whitespace_depends_on_the_backslash() {
        for (script, want) in [
            // No backslash: the run separates, and the whole of it goes.
            ("a text", "text\n"),
            ("a    text", "text\n"),
            ("a \ttext", "text\n"),
            // Backslash: the whitespace is the first line of the text.
            (r"a\ text", " text\n"),
            (r"a\    text", "    text\n"),
            ("a\\\t\ttext", "\t\ttext\n"),
            // Backslash then newline: the newline separates, spaces do not.
            ("a\\\n  indented", "  indented\n"),
            ("a\\\nindented", "indented\n"),
            // Whitespace-only text is still text, not nothing.
            ("a\\ ", " \n"),
            ("a\\   ", "   \n"),
            // `$a\` at the very end of a script: empty text (it only adds
            // a missing final newline).
            ("a\\", ""),
        ] {
            let cmds = parse(script).unwrap();
            match &cmds[0].command {
                Command::Append(t) => assert_eq!(t, want, "script: {script:?}"),
                other => panic!("script {script:?}: expected Append, got {other:?}"),
            }
        }
    }

    /// `i` and `c` share the text parser, so they must agree with `a`.
    #[test]
    fn insert_and_change_agree_with_append_on_whitespace() {
        for (script, want) in [
            (r"i\    deep", "    deep\n"),
            (r"c\    deep", "    deep\n"),
            ("i    deep", "deep\n"),
            ("c    deep", "deep\n"),
        ] {
            let cmds = parse(script).unwrap();
            let got = match &cmds[0].command {
                Command::Insert(t) | Command::Change(t) => t.as_str(),
                other => panic!("script {script:?}: expected Insert/Change, got {other:?}"),
            };
            assert_eq!(got, want, "script: {script:?}");
        }
    }

    #[test]
    fn parse_last_line_address() {
        let cmds = parse("$d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Single {
                addr: Address::Last,
                ..
            } => {}
            other => panic!("expected Last address, got {other:?}"),
        }
    }

    #[test]
    fn address_without_command_is_error() {
        assert!(parse("123").is_err());
        assert!(parse("1,5").is_err());
        assert!(parse("/foo/").is_err());
        assert!(parse("$").is_err());
        assert!(parse("1;p").is_err());
        assert!(parse("1\np").is_err());
    }

    #[test]
    fn comment_after_address_is_error() {
        assert!(parse("1 # comment").is_err());
    }

    #[test]
    fn label_with_address_is_error() {
        assert!(parse("1:loop").is_err());
        assert!(parse("/foo/ :loop").is_err());
        assert!(parse(":loop").is_ok());
    }

    #[test]
    fn empty_script_is_ok() {
        assert!(parse("").is_ok());
        assert!(parse("  \n; # comment\n").is_ok());
    }

    #[test]
    fn parse_step_address() {
        let cmds = parse("0~2d").unwrap();
        assert_eq!(cmds.len(), 1);
        match &cmds[0].address {
            AddressRange::Single {
                addr: Address::Step { first: 0, step: 2 },
                ..
            } => {}
            other => panic!("expected Step address, got {other:?}"),
        }
    }
    // -- POSIX / GNU syntax rules --

    fn parse_err(script: &str) -> String {
        match parse(script) {
            Err(e) => e.to_string(),
            Ok(cmds) => panic!("script {script:?} should be rejected, got {cmds:?}"),
        }
    }

    #[test]
    fn commands_must_be_separated() {
        assert!(parse_err("p p").contains("extra characters after command"));
        assert!(parse_err("dp").contains("extra characters after command"));
        assert!(parse_err("y/a/b/x").contains("extra characters after command"));
        assert!(parse_err("{p} p").contains("extra characters after command"));
        assert!(parse("p;p").is_ok());
        assert!(parse("p\np").is_ok());
        assert!(parse("p # comment").is_ok());
        assert!(parse("{p}").is_ok());
        assert!(parse("{p};p").is_ok());
    }

    #[test]
    fn unmatched_braces() {
        assert!(parse_err("p;}").contains("unexpected `}'"));
        assert!(parse_err("}").contains("unexpected `}'"));
        assert!(parse_err("{p").contains("unmatched `{'"));
    }

    #[test]
    fn multiple_negations_are_rejected() {
        assert!(parse_err("1!!p").contains("multiple `!'s"));
        assert!(parse_err("1! !p").contains("multiple `!'s"));
        assert!(parse("1! p").is_ok());
    }

    #[test]
    fn line_address_zero() {
        assert!(parse_err("0p").contains("line address 0"));
        assert!(parse_err("0,5p").contains("line address 0"));
        assert!(parse_err("0~0p").contains("line address 0"));
        assert!(parse("0rf").is_ok());
        assert!(parse("0~0 r f").is_ok());
        for script in ["0!rf", "0Rf", "0,1rf", "0{rf\n}"] {
            assert!(parse_err(script).contains("line address 0"), "{script}");
        }
        // GNU: a range may end at line 0 (it then covers only its start).
        assert!(parse("1,0p").is_ok());
        assert!(parse("0,/x/p").is_ok());
        assert!(parse("0~3p").is_ok());
    }

    #[test]
    fn gnu_range_ends() {
        let cmds = parse("1,+2p;3,~4p").unwrap();
        assert!(matches!(
            cmds[0].address,
            AddressRange::Range {
                end: Address::Following(2),
                ..
            }
        ));
        assert!(matches!(
            cmds[1].address,
            AddressRange::Range {
                end: Address::MultipleOf(4),
                ..
            }
        ));
        // No number is 0, and blanks may come before one (GNU).
        for script in ["1,+p", "1,~p", "1,+!p", "1,~ 2p", "1,+ 2p", "1~ 2p"] {
            assert!(parse(script).is_ok(), "{script}");
        }
    }

    #[test]
    fn regex_address_flags() {
        let cmds = parse("/x/IMp").unwrap();
        match &cmds[0].address {
            AddressRange::Single {
                addr:
                    Address::Regex {
                        case_insensitive,
                        multiline,
                        ..
                    },
                ..
            } => assert!(*case_insensitive && *multiline),
            other => panic!("unexpected address: {other:?}"),
        }
    }

    #[test]
    fn quit_takes_one_address() {
        assert!(parse_err("1,2q").contains("only uses one address"));
        assert!(parse_err("1,2Q").contains("only uses one address"));
        assert!(parse("1,2p").is_ok());
        assert!(parse("$q 5").is_ok());
    }

    #[test]
    fn substitute_flags_may_be_separated_by_blanks() {
        match &parse("s/a/b/g 2 p\tw /dev/null").unwrap()[0].command {
            Command::Substitute(s) => {
                assert!(s.global && s.print);
                assert_eq!(s.nth, Some(2));
                assert_eq!(s.write_file.as_deref(), Some("/dev/null"));
            }
            other => panic!("expected Substitute, got {other:?}"),
        }
        assert!(parse_err("s/a/b/ q").contains("unknown option to `s'"));
    }

    #[test]
    fn substitute_flag_errors() {
        assert!(parse_err("s/a/b/0").contains("may not be zero"));
        assert!(parse_err("s/a/b/x").contains("unknown option to `s'"));
        assert!(parse_err("s/a/b/gx").contains("unknown option to `s'"));
        assert!(parse_err("s/a/b/gg").contains("multiple `g'"));
        assert!(parse_err("s/a/b/pp").contains("multiple `p'"));
        assert!(parse_err("s/a/b/2g3").contains("multiple number"));
        assert!(parse_err("s/a/b").contains("unterminated `s' command"));
        assert!(parse_err("s/a\nb/c/").contains("unterminated `s' command"));
        assert!(parse_err("s/a/b\nc/").contains("unterminated `s' command"));
        assert!(parse("s/a/b/2gpIMe").is_ok());
        assert!(parse("s/a/b/ ;p").is_ok());
    }

    #[test]
    fn substitute_escapes_in_pattern() {
        let pattern = |script: &str| match &parse(script).unwrap()[0].command {
            Command::Substitute(s) => s.pattern.clone(),
            other => panic!("expected Substitute, got {other:?}"),
        };
        assert_eq!(pattern(r"s|a\|b|X|"), "a|b");
        assert_eq!(pattern(r"s/a\nb/X/"), "a\nb");
        assert_eq!(pattern("s/a\\\nb/X/"), "a\nb");
        assert_eq!(pattern(r"s/a\.b/X/"), r"a\.b");
    }

    #[test]
    fn transliterate_decodes_escapes() {
        match &parse(r"y/\/\n\\\t/ab\x63d/").unwrap()[0].command {
            Command::Transliterate { from, to } => {
                assert_eq!(from, &[b"/", b"\n", b"\\", b"\t"]);
                assert_eq!(to, &[b"a", b"b", b"c", b"d"]);
            }
            other => panic!("expected Transliterate, got {other:?}"),
        }
        assert!(parse_err("y/ab/c/").contains("different lengths"));
    }

    #[test]
    fn text_commands_need_text() {
        assert!(parse_err("a").contains("expected \\ after"));
        // GNU sed 4.9: a newline right after `a`/`i`/`c` is an empty line
        // of text, but the end of a piece of the script is an error.
        let cmds = parse("1i\np").unwrap();
        assert!(matches!(&cmds[0].command, Command::Insert(t) if t == "\n"));
        assert!(matches!(cmds[1].command, Command::Print));
        // `v` rejects versions newer than GNU sed 4.9 (checked against it).
        for v in [
            "", "0", "4", "4.2", "4.9", "4.09", "04.9", "4-1", "3.99", "4.8.9",
        ] {
            assert!(parse(&format!("v {v}")).is_ok(), "{v}");
        }
        for v in [
            "5", "10", "4.10", "4.90", "4.9.1", "4.9x", "45", "4x", "4.a", "x",
        ] {
            assert!(
                parse_err(&format!("v {v}")).contains("newer version"),
                "{v}"
            );
        }
        // A label ends at a comment.
        let cmds = parse("bx#c\np;:x#d").unwrap();
        assert!(matches!(&cmds[0].command, Command::Branch(Some(l)) if l == "x"));
        assert!(matches!(&cmds[2].command, Command::Label(l) if l == "x"));
        assert!(matches!(
            &parse("b#c").unwrap()[0].command,
            Command::Branch(None)
        ));
        // Only the first `^` in a bracket negates: `[^^]` and `[^^]]`.
        assert!(parse("s/[^^]/X/").is_ok());
        assert!(parse("/[^^]/d").is_ok());
        assert!(parse("s/[^]^]/X/").is_ok());
        // Blanks may come before address flags (GNU).
        let cmds = parse("/a/ I p").unwrap();
        assert!(matches!(
            &cmds[0].address,
            AddressRange::Single {
                addr: Address::Regex {
                    case_insensitive: true,
                    ..
                },
                ..
            }
        ));
        assert!(matches!(cmds[0].command, Command::Print));
        assert!(parse("/A/ I,/B/\tI M p").is_ok());
        // ...and `;` is no command (GNU: "unknown command").
        assert!(parse("/a/;p").is_err());
        // A backslash ending an -e piece doesn't continue `s` or `y`.
        for (script, end) in [
            ("s/a/x\\\ny/\n", 6),
            ("y/a/\\\n/\n", 5),
            ("s/a\\\n/x/\n", 4),
        ] {
            assert!(
                parse_chunks(script, &[end])
                    .unwrap_err()
                    .to_string()
                    .contains("unterminated"),
                "{script:?}"
            );
            assert!(parse(script).is_ok(), "{script:?}");
        }
        assert!(
            parse_chunks("a\np\n", &[1])
                .unwrap_err()
                .to_string()
                .contains("expected \\ after")
        );
        assert!(parse("$a\\").is_ok());
    }

    #[test]
    fn deeply_nested_blocks_are_an_error() {
        let nested = |n: usize| format!("{}p{}", "{".repeat(n), "}".repeat(n));
        assert!(crate::eval(&nested(MAX_DEPTH), "a\n").is_ok());
        assert!(parse_err(&nested(MAX_DEPTH + 1)).contains("nested"));
        assert!(parse_err(&nested(100_000)).contains("nested"));
        // Depth, not the number of blocks.
        assert!(parse(&"{p}\n".repeat(MAX_DEPTH * 2)).is_ok());
    }

    #[test]
    fn substitute_accepts_a_crlf_line_end() {
        // GNU sed 4.9: only `s` does, and only before a real newline.
        assert!(parse("s/a/b/\r\np").is_ok());
        assert!(parse("{s/a/b/g \r\n\r\n}").is_ok());
        for script in ["s/a/b/\r", "s/a/b/\r;p", "s/a/b/\r\r\n", "p\r\n"] {
            assert!(parse(script).is_err(), "{script:?}");
        }
        assert!(parse_chunks("s/a/b/\r\n", &[7]).is_err());
    }

    #[test]
    fn transliterate_ends_before_escapes_are_decoded() {
        // GNU sed 4.9: the delimiter after `\c` still ends the side.
        for script in [r"y/a/\c//", r"y,a,\c,,", r"y/a/\c/", r"y/\c//a/"] {
            assert!(parse(script).is_err(), "{script}");
        }
        assert!(parse(r"y//\c/").is_ok());
        let cmds = parse(r"y/a/\c\//").unwrap();
        assert!(matches!(
            &cmds[0].command,
            Command::Transliterate { to, .. } if *to == [b"o".to_vec()]
        ));
    }

    #[test]
    fn only_c_blanks_count_as_blanks() {
        // GNU sed 4.9: no Unicode blanks, and a carriage return is one only
        // before a command.
        for script in [
            "\u{a0}p",
            "p;\u{a0}p",
            "p\r",
            "p\r\np",
            "{p}\r",
            "s/a/b/\r",
            "q5\r",
        ] {
            assert!(parse(script).is_err(), "{script:?}");
        }
        for script in [
            "\rp",
            "p;\x0bp",
            "{\x0cp}",
            "b x\u{a0}y;:x\u{a0}y",
            "b x\ry;:x\ry",
        ] {
            assert!(parse(script).is_ok(), "{script:?}");
        }
    }

    #[test]
    fn labels() {
        assert!(parse_err(":").contains("lacks a label"));
        assert!(parse_err(": ;p").contains("lacks a label"));
        // A label ends at a blank; what follows is the next command.
        let cmds = parse(":a p").unwrap();
        assert!(matches!(&cmds[0].command, Command::Label(l) if l == "a"));
        assert!(matches!(cmds[1].command, Command::Print));
        let cmds = parse("t a p").unwrap();
        assert!(matches!(&cmds[0].command, Command::BranchIfSub(Some(l)) if l == "a"));
        assert!(matches!(cmds[1].command, Command::Print));
        assert!(parse_err(":a 1").contains("missing command"));
        assert!(parse_err(":a}").contains("unexpected `}'"));
        assert!(parse("! :a").is_ok());
        assert!(parse_err("!;p").contains("missing command"));
        assert!(parse_err("p;!").contains("missing command"));
        assert!(parse_err("1!\np").contains("missing command"));
        assert!(parse_err("1 :a").contains("doesn't want any addresses"));
        match &parse("b end;p").unwrap()[0].command {
            Command::Branch(Some(l)) => assert_eq!(l, "end"),
            other => panic!("expected Branch, got {other:?}"),
        }
        match &parse("{b end}").unwrap()[0].command {
            Command::Block(cmds) => {
                assert!(matches!(&cmds[0].command, Command::Branch(Some(l)) if l == "end"))
            }
            other => panic!("expected Block, got {other:?}"),
        }
    }

    #[test]
    fn filenames_run_to_end_of_line() {
        match &parse("w out;p\np").unwrap()[0].command {
            Command::WriteFile(f) => assert_eq!(f, "out;p"),
            other => panic!("expected WriteFile, got {other:?}"),
        }
        match &parse("s/a/b/w out }").unwrap()[0].command {
            Command::Substitute(s) => assert_eq!(s.write_file.as_deref(), Some("out }")),
            other => panic!("expected Substitute, got {other:?}"),
        }
        assert!(parse_err("r").contains("missing filename"));
        assert!(parse_err("w   ").contains("missing filename"));
    }

    #[test]
    fn list_and_quit_arguments() {
        assert!(matches!(
            parse("l 5").unwrap()[0].command,
            Command::List(Some(5))
        ));
        assert!(matches!(
            parse("l").unwrap()[0].command,
            Command::List(None)
        ));
        assert!(matches!(
            parse("q5").unwrap()[0].command,
            Command::Quit(Some(5))
        ));
        assert!(matches!(
            parse("Q 3").unwrap()[0].command,
            Command::QuitNoprint(Some(3))
        ));
        assert!(matches!(
            parse("Q 4294967297").unwrap()[0].command,
            Command::QuitNoprint(Some(1))
        ));
        assert!(matches!(
            parse("q 99999999999999999999999").unwrap()[0].command,
            Command::Quit(Some(-1))
        ));
    }

    #[test]
    fn hash_n_first_line_means_quiet() {
        assert!(script_requests_quiet("#n"));
        assert!(script_requests_quiet("#n\np"));
        // GNU: any script starting with `#n`.
        assert!(script_requests_quiet("#nx\np"));
        assert!(!script_requests_quiet(" #n\np"));
        assert!(!script_requests_quiet("p\n#n"));
    }
}
