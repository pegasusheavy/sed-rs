// The sed execution engine.
//
// Compiles parsed commands into an internal representation with pre-compiled
// regexes, then processes input line-by-line applying the sed cycle:
//   1. Read a line into the pattern space
//   2. Execute all commands
//   3. Unless -n, print the pattern space
//   4. Flush any queued output (from a, r, etc.)
//
// Everything runs on bytes, not `str`: input need not be UTF-8, and a line
// keeps every byte it had, `\r` included. Regexes are `regex::bytes`
// regexes in Unicode mode, so `.` matches a whole UTF-8 character and
// invalid bytes pass through untouched.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use regex::bytes::{Captures, Regex, RegexBuilder};

use crate::bre::{Syntax, parse_control, parse_escape_value, translate_pattern_full};
use crate::cli::Options;
use crate::command::{Address, AddressRange, Command, SedCommand};
use crate::error::{Error, Result};
use crate::raw;

/// The default wrap width of the `l` command (GNU's `-l` default).
const DEFAULT_LINE_LENGTH: usize = 70;

/// The memory one compiled regex may take. The regex crate's default of
/// 10 MiB is too small for large intervals of Unicode classes, such as
/// `[[:alnum:]]\{1,255\}`.
const REGEX_SIZE_LIMIT: usize = 256 << 20;

/// The same for a sandboxed script, which may not be trusted: the regex
/// crate's default for one regex, and a limit on all of them together.
const SANDBOX_REGEX_SIZE_LIMIT: usize = 10 << 20;
const SANDBOX_TOTAL_REGEX_SIZE: usize = 64 << 20;

// ---------------------------------------------------------------------------
// Compiled command representation
// ---------------------------------------------------------------------------

/// A regex used by an address or `s`: an index into `Engine::regexes`, or
/// `None` for the empty regex, which means "the last regex used".
type RegexRef = Option<usize>;

enum CompiledAddress {
    Line(usize),
    Last,
    Regex(RegexRef),
    Step { first: usize, step: usize },
    Following(usize),
    MultipleOf(usize),
}

struct CompiledAddressRange {
    kind: CompiledAddressKind,
    negated: bool,
}

enum CompiledAddressKind {
    None,
    Single(CompiledAddress),
    Range(CompiledAddress, CompiledAddress),
}

impl CompiledAddressRange {
    fn none() -> Self {
        Self {
            kind: CompiledAddressKind::None,
            negated: false,
        }
    }
}

struct CompiledSubstitute {
    pattern: RegexRef,
    replacement: Vec<ReplacePart>,
    global: bool,
    print: bool,
    nth: Option<usize>,
    execute: bool,
    print_before_execute: bool,
    write_file: Option<usize>,
}

enum CompiledCommand {
    ScopeStart,
    ScopeEnd,
    Substitute(CompiledSubstitute),
    Transliterate(HashMap<Vec<u8>, Vec<u8>>),
    Print,
    PrintFirstLine,
    PrintLineNumber,
    List(Option<usize>),
    Delete,
    DeleteFirstLine,
    Next,
    NextAppend,
    HoldReplace,
    HoldAppend,
    GetReplace,
    GetAppend,
    Exchange,
    Append(Vec<u8>),
    Insert(Vec<u8>),
    Change(Vec<u8>),
    /// Branches hold their target index (`None` = end of script).
    Branch(Option<usize>),
    BranchIfSub(Option<usize>),
    BranchIfNotSub(Option<usize>),
    ReadFile(PathBuf),
    /// `0rFILE`: the file goes before the first line.
    InsertFile(PathBuf),
    ReadLine(PathBuf),
    /// Index into `Engine::wfiles`.
    WriteFile(usize),
    WriteFirstLine(usize),
    PrintFileName,
    Execute(Option<String>),
    Quit(i32),
    QuitNoprint(i32),
    ClearPattern,
    Noop,
}

struct CompiledSedCommand {
    address: CompiledAddressRange,
    command: CompiledCommand,
}

// ---------------------------------------------------------------------------
// Flow control
// ---------------------------------------------------------------------------

enum Flow {
    /// Continue to next command
    Continue,
    /// Jump to another command
    Jump(usize),
    /// End the cycle normally: auto-print, then flush the append queue
    EndCycle,
    /// End the cycle without auto-printing (`d`, `c`)
    Delete,
    /// Restart the script on the current pattern space without reading a
    /// new line (`D`)
    RestartScript,
    /// Stop: `q` (auto-print first) or `Q` (don't)
    Quit { code: i32, print: bool },
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// A compiled regex.
struct SedRegex {
    re: Regex,
    /// What an address matches with instead: see
    /// `bre::Translated::for_address`.
    for_address: Option<Regex>,
    /// A match can't start inside a UTF-8 character (GNU, for some
    /// patterns): see `bre::Translated::char_steps`.
    char_steps: bool,
    flags: RegexFlags,
    /// Built when first needed: see `start_by_chars`.
    by_chars: OnceLock<Regex>,
    /// How many groups the sed pattern has.
    groups: usize,
    /// It belongs to an address, not to an `s`.
    from_address: bool,
}

impl SedRegex {
    /// The first match starting at `from` or later.
    fn captures_at<'t>(&self, text: &'t [u8], from: usize) -> Option<Captures<'t>> {
        if !self.char_steps {
            return self.re.captures_at(text, from);
        }
        let from = next_char_start(text, from);
        if self.by_chars.get().is_none() {
            let captures = self.re.captures_at(text, from)?;
            if !inside_utf8_char(text, captures.get(0)?.start()) {
                return Some(captures);
            }
        }
        let start = self.start_by_chars(text, from)?;
        self.re.captures_at(text, start)
    }

    fn is_match(&self, text: &[u8]) -> bool {
        if self
            .for_address
            .as_ref()
            .is_some_and(|re| re.is_match(text))
        {
            return true;
        }
        match self.re.find(text) {
            Some(m) if self.char_steps && inside_utf8_char(text, m.start()) => {
                self.start_by_chars(text, 0).is_some()
            }
            found => found.is_some(),
        }
    }

    /// Where the first match that doesn't start inside a UTF-8 character
    /// starts, from the character boundary `from` on.
    ///
    /// Skipping the other matches one by one could take quadratic time. This
    /// regex steps over whole characters to reach a match. It prefers a
    /// character to its single bytes, so it only finds a match inside one if
    /// there is no other.
    fn start_by_chars(&self, text: &[u8], from: usize) -> Option<usize> {
        let regex = self.by_chars.get_or_init(|| {
            self.flags
                .builder(&format!(
                    r"(?:[\x00-\x{{10FFFF}}]|(?-u:[\x80-\xFF]))*?({})",
                    self.re.as_str()
                ))
                // The regex alone was within the limits.
                .size_limit(usize::MAX)
                .nest_limit(1000)
                .build()
                .expect("a valid regex stays valid in a group")
        });
        let start = regex.captures_at(text, from)?.get(1)?.start();
        (!inside_utf8_char(text, start)).then_some(start)
    }
}

/// The flags a regex is compiled with.
#[derive(Clone, Copy)]
struct RegexFlags {
    case_insensitive: bool,
    multiline: bool,
    null_data: bool,
}

impl RegexFlags {
    fn builder(self, regex: &str) -> RegexBuilder {
        let mut builder = RegexBuilder::new(regex);
        builder
            .case_insensitive(self.case_insensitive)
            // With -z, GNU's `M` anchors `^`/`$` at NULs, not newlines (and
            // `.` and `[^...]` stop at both: see translate_pattern_mode).
            .multi_line(self.multiline)
            .line_terminator(if self.null_data { b'\0' } else { b'\n' })
            // In sed the pattern space is one string: `.` matches the
            // newlines that `N` and `G` put into it, except in multi-line
            // (`M`) mode, where each line is matched on its own (GNU).
            .dot_matches_new_line(!self.multiline);
        builder
    }
}

pub struct Engine {
    commands: Vec<CompiledSedCommand>,
    regexes: Vec<SedRegex>,
    /// Files named by `w`, `W` and `s///w`, opened (and truncated) once per
    /// run before any input is read, as POSIX requires.
    wfiles: Vec<String>,
    quiet: bool,
    null_data: bool,
    separate: bool,
    unbuffered: bool,
    posix: bool,
    follow_symlinks: bool,
    line_length: usize,
}

/// Per-stream state. A new one starts for every file in `-s`/`-i` mode,
/// as in GNU sed (line numbers, hold space and open ranges all reset).
struct State {
    line_number: usize,
    pattern_space: Vec<u8>,
    /// Whether the line in the pattern space ended with a newline. The last
    /// line of a file may not, and is then written back without one.
    chomped: bool,
    hold_space: Vec<u8>,
    /// `chomped` for the hold space: like GNU, the "no final newline" mark
    /// travels with the text through `h`, `H`, `g`, `G` and `x`.
    hold_chomped: bool,
    append_queue: Vec<Appended>,
    last_sub_success: bool,
    range: Vec<RangeState>,
    /// Name of the current input file (for the `F` command); "-" for stdin.
    filename: Vec<u8>,
    regexes: RegexHistory,
}

/// What an empty regex depends on. Unlike the rest of the state this carries
/// over from file to file under `-s` and `-i`, as in GNU sed.
#[derive(Default)]
struct RegexHistory {
    /// The last regex used.
    last: Option<usize>,
    /// Address regexes that an `s` with an empty regex has used.
    reused: HashSet<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum RangeState {
    Inactive,
    /// In range. `end_line` is the last line for `addr1,+N` and
    /// `addr1,~N`.
    Active {
        end_line: Option<usize>,
    },
    /// A range starting at a line number that has ended: it can't start
    /// again.
    Closed,
}

/// Output queued for the end of the cycle.
enum Appended {
    /// `a` text, written as is.
    Text(Vec<u8>),
    /// An `R` line, with whether it ended in a delimiter (the file's last
    /// line may not: GNU then writes it without one).
    Line(Vec<u8>, bool),
    /// An `r` file, read when the queue is flushed.
    File(PathBuf),
}

impl State {
    fn new(num_commands: usize) -> Self {
        Self {
            line_number: 0,
            pattern_space: Vec::new(),
            chomped: true,
            hold_space: Vec::new(),
            hold_chomped: true,
            append_queue: Vec::new(),
            last_sub_success: false,
            range: vec![RangeState::Inactive; num_commands],
            filename: b"-".to_vec(),
            regexes: RegexHistory::default(),
        }
    }
}

/// State shared by all the streams of one run.
struct RunCtx {
    wfiles: Vec<Output<Box<dyn Write>>>,
    /// Which `wfiles` entries are `/dev/stdout`: written to the main output
    /// instead, so they interleave with it correctly.
    wfile_is_stdout: Vec<bool>,
    /// Standard input, for the `-` operand and `R /dev/stdin`.
    stdin: Stdin,
    /// Readers for the other `R` files, keyed by path, opened before the
    /// first line is read (as in GNU sed). `None` means the file could not
    /// be opened.
    r_readers: HashMap<PathBuf, Option<Ending<io::BufReader<fs::File>>>>,
    /// The regexes used so far, between one input and the next.
    regexes: RegexHistory,
    /// An input file could not be read (exit status 2).
    bad_input: bool,
}

/// A writer that knows whether the last thing written to it was a line
/// without its terminator (the last line of input had none). Writing
/// anything more first supplies the missing terminator, as GNU sed does.
struct Output<W: Write> {
    inner: W,
    missing_newline: bool,
    delimiter: u8,
    /// Flush after everything written (`-u`).
    unbuffered: bool,
}

impl<W: Write> Output<W> {
    fn new(inner: W, delimiter: u8, unbuffered: bool) -> Self {
        Self {
            inner,
            missing_newline: false,
            delimiter,
            unbuffered,
        }
    }

    fn prepare(&mut self) -> io::Result<()> {
        if self.missing_newline {
            self.missing_newline = false;
            self.inner.write_all(&[self.delimiter])?;
        }
        Ok(())
    }

    /// End an unterminated last line with the delimiter.
    fn terminate(&mut self) -> io::Result<()> {
        self.prepare()?;
        self.written()
    }

    /// Write raw bytes.
    fn raw(&mut self, data: &[u8]) -> io::Result<()> {
        self.prepare()?;
        self.inner.write_all(data)?;
        self.written()
    }

    /// Write a line followed by the record delimiter.
    fn line(&mut self, data: &[u8]) -> io::Result<()> {
        self.prepare()?;
        self.inner.write_all(data)?;
        self.inner.write_all(&[self.delimiter])?;
        self.written()
    }

    /// Write (part of) the pattern space: terminated only if the input line
    /// was.
    fn pattern(&mut self, data: &[u8], chomped: bool) -> io::Result<()> {
        self.prepare()?;
        self.inner.write_all(data)?;
        if chomped {
            self.inner.write_all(&[self.delimiter])?;
        } else {
            self.missing_newline = true;
        }
        self.written()
    }

    /// With `-u`, pass on what was written at once: the script may wait for
    /// more input (`n`, `N`) before its cycle ends.
    fn written(&mut self) -> io::Result<()> {
        if self.unbuffered {
            self.inner.flush()?;
        }
        Ok(())
    }

    /// Write `i`/`c` text: its trailing newline becomes the record
    /// delimiter. Empty text writes nothing.
    fn text(&mut self, text: &[u8]) -> io::Result<()> {
        match text.strip_suffix(b"\n") {
            Some(body) => self.line(body),
            None if text.is_empty() => self.prepare(),
            None => self.raw(text),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Report a problem that doesn't end the run. Unlike `eprintln!`, this
/// doesn't panic when standard error can't be written.
fn warn(message: std::fmt::Arguments) {
    let _ = writeln!(io::stderr(), "sed: {message}");
}

/// An I/O error message without Rust's " (os error N)" suffix, the way C's
/// `strerror` (and so GNU sed) prints it.
fn strerror(e: &io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error ") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// Check that every `\N` of a replacement is a group of `regex`.
fn check_references(replacement: &[ReplacePart], regex: &SedRegex) -> Result<()> {
    for part in replacement {
        if let ReplacePart::Group(n) = part {
            if *n > regex.groups {
                return Err(Error::Parse(format!(
                    "invalid reference \\{n} on `s' command's RHS"
                )));
            }
        }
    }
    Ok(())
}

/// The fatal error for a file of `r` or `R` that opened but can't be read.
fn read_error(path: &Path, e: &io::Error) -> Error {
    Error::Fatal(format!("read error on {}: {}", path.display(), strerror(e)))
}

impl Engine {
    pub fn new(parsed: Vec<SedCommand>, options: &Options) -> Result<Self> {
        Self::compile(parsed, options, false)
    }

    /// Check a script for errors. It may yet turn out to be one to sandbox,
    /// so this takes no more memory than a sandboxed script may, and leaves
    /// regexes that need more to [`new`](Self::new).
    pub(crate) fn check(parsed: Vec<SedCommand>, options: &Options) -> Result<()> {
        Self::compile(parsed, options, true).map(|_| ())
    }

    fn compile(parsed: Vec<SedCommand>, options: &Options, check_only: bool) -> Result<Self> {
        let mut compiler = Compiler {
            extended: options.extended_regexp,
            sandbox: options.sandbox,
            check_only,
            sandbox_regex_budget: SANDBOX_TOTAL_REGEX_SIZE,
            null_data: options.null_data,
            posix: options.posix,
            commands: Vec::new(),
            labels: HashMap::new(),
            regexes: Vec::new(),
            wfiles: Vec::new(),
        };
        compiler.flatten_and_compile(parsed)?;
        let Compiler {
            mut commands,
            labels,
            regexes,
            wfiles,
            ..
        } = compiler;
        resolve_labels(&mut commands, &labels)?;
        Ok(Self {
            commands: commands.into_iter().map(|(cmd, _)| cmd).collect(),
            regexes,
            wfiles,
            quiet: options.quiet,
            null_data: options.null_data,
            separate: options.separate,
            unbuffered: options.unbuffered,
            posix: options.posix,
            follow_symlinks: options.follow_symlinks,
            line_length: options.line_length.unwrap_or(DEFAULT_LINE_LENGTH),
        })
    }

    fn delimiter(&self) -> u8 {
        if self.null_data { b'\0' } else { b'\n' }
    }

    /// Open the `w` files for a run. `/dev/stdout` is the main output
    /// unless `stdout_is_output` is false (in-place editing), when it is the
    /// real standard output.
    fn open_run(&self, stdout_is_output: bool) -> Result<RunCtx> {
        let mut wfiles: Vec<Output<Box<dyn Write>>> = Vec::new();
        let mut wfile_is_stdout = Vec::new();
        for name in &self.wfiles {
            let (writer, is_stdout): (Box<dyn Write>, bool) = match name.as_str() {
                "/dev/stdout" if stdout_is_output => (Box::new(io::sink()), true),
                "/dev/stdout" => (Box::new(io::stdout()), false),
                "/dev/stderr" => (Box::new(io::stderr()), false),
                // Not opened by name: that would empty a redirected file.
                DEV_STDIN => (Box::new(StdinWriter), false),
                path => {
                    let file = fs::File::create(raw::to_os_string(path)).map_err(|e| {
                        Error::Fatal(format!("couldn't open file {path}: {}", strerror(&e)))
                    })?;
                    (Box::new(io::BufWriter::new(file)), false)
                }
            };
            wfiles.push(Output::new(writer, self.delimiter(), self.unbuffered));
            wfile_is_stdout.push(is_stdout);
        }
        let mut r_readers = HashMap::new();
        for cmd in &self.commands {
            if let CompiledCommand::ReadLine(path) = &cmd.command {
                if path.as_os_str() != DEV_STDIN {
                    r_readers.entry(path.clone()).or_insert_with(|| {
                        let file = fs::File::open(path).ok()?;
                        Some(Ending::new(io::BufReader::new(file)))
                    });
                }
            }
        }
        Ok(RunCtx {
            stdin: Stdin::new(self.unbuffered),
            wfiles,
            wfile_is_stdout,
            r_readers,
            regexes: RegexHistory::default(),
            bad_input: false,
        })
    }

    fn flush_wfiles(ctx: &mut RunCtx) -> Result<()> {
        for w in &mut ctx.wfiles {
            w.flush()?;
        }
        Ok(())
    }

    /// Process files (or stdin if empty) and write results to stdout.
    /// `-` names standard input. Returns the exit status: the `q`/`Q` exit
    /// code if one was given, else 2 if an input file couldn't be read,
    /// else 0.
    pub fn run(&self, files: &[PathBuf]) -> Result<i32> {
        use io::IsTerminal;
        let stdout = io::stdout().lock();
        // At a terminal everything shows as soon as it is written.
        let unbuffered = self.unbuffered || stdout.is_terminal();
        let writer = io::BufWriter::new(stdout);
        self.run_with(files, Output::new(writer, self.delimiter(), unbuffered))
    }

    /// [`run`](Self::run), writing to `writer` instead of standard output.
    #[cfg(test)]
    fn run_to<W: Write>(&self, files: &[PathBuf], writer: W) -> Result<i32> {
        self.run_with(
            files,
            Output::new(writer, self.delimiter(), self.unbuffered),
        )
    }

    fn run_with<W: Write>(&self, files: &[PathBuf], mut out: Output<W>) -> Result<i32> {
        let mut ctx = self.open_run(true)?;

        let sources: Vec<Source> = if files.is_empty() {
            vec![Source::Stdin]
        } else {
            files
                .iter()
                .map(|p| {
                    if p.as_os_str() == "-" {
                        Source::Stdin
                    } else {
                        Source::Path(p.clone(), self.follow_symlinks)
                    }
                })
                .collect()
        };

        let mut quit = None;
        if self.separate {
            for source in sources {
                let mut input = Input::new(vec![source], self.delimiter(), ctx.stdin.clone());
                let result = self.process_input(&mut input, &mut out, &mut ctx);
                ctx.bad_input |= input.bad_input;
                quit = result?;
                if quit.is_some() {
                    break;
                }
            }
        } else {
            let mut input = Input::new(sources, self.delimiter(), ctx.stdin.clone());
            let result = self.process_input(&mut input, &mut out, &mut ctx);
            ctx.bad_input |= input.bad_input;
            quit = result?;
        }

        out.flush()?;
        Self::flush_wfiles(&mut ctx)?;
        Ok(exit_status(quit, ctx.bad_input))
    }

    /// Process files in-place, optionally creating backups. A `*` in the
    /// suffix is replaced by the file's path as given, so `-i 'bak/*'` keeps
    /// the backups under a `bak` directory in the current one. Returns the exit status
    /// as [`run`](Self::run) does.
    pub fn run_in_place(
        &self,
        files: &[PathBuf],
        backup_suffix: impl AsRef<std::ffi::OsStr>,
    ) -> Result<i32> {
        let backup_suffix = backup_suffix.as_ref();
        let mut ctx = self.open_run(false)?;
        let mut quit = None;
        for path in files {
            // Without --follow-symlinks a symlink is replaced by the edited
            // file, as in GNU sed; with it, the file it points to is edited.
            let path = &if self.follow_symlinks {
                follow_symlink(path)?
            } else {
                path.clone()
            };
            let file = match fs::File::open(path) {
                Ok(f) => f,
                Err(e) => {
                    warn(format_args!(
                        "can't read {}: {}",
                        path.display(),
                        strerror(&e)
                    ));
                    ctx.bad_input = true;
                    continue;
                }
            };
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(Error::Fatal(format!(
                    "couldn't edit {}: not a regular file",
                    path.display()
                )));
            }

            let dir = match path.parent() {
                Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
                _ => PathBuf::from("."),
            };
            let temp = tempfile::NamedTempFile::new_in(&dir)?;
            copy_owner_and_mode(path, &file, &metadata, temp.as_file());

            let name = path.display().to_string();
            let mut input = Input::new(
                vec![Source::Reader(
                    Box::new(io::BufReader::new(file)),
                    name,
                    raw::path_bytes(path),
                )],
                self.delimiter(),
                ctx.stdin.clone(),
            );
            {
                let mut out = Output::new(
                    io::BufWriter::new(temp.as_file()),
                    self.delimiter(),
                    self.unbuffered,
                );
                quit = self.process_input(&mut input, &mut out, &mut ctx)?;
                out.flush()?;
            }
            // After a `q` the original is still open, and Windows doesn't
            // replace an open file.
            drop(input);
            // Lines that `w` took out of this file must be safe before the
            // file is replaced.
            Self::flush_wfiles(&mut ctx)?;

            if !backup_suffix.is_empty() {
                let backup = backup_name(path, backup_suffix);
                fs::rename(path, &backup).map_err(|e| {
                    Error::Fatal(format!(
                        "cannot rename {}: {}",
                        path.display(),
                        strerror(&e)
                    ))
                })?;
            }
            temp.persist(path)?;

            if quit.is_some() {
                break;
            }
        }
        Ok(exit_status(quit, ctx.bad_input))
    }

    /// Process input from a buffered reader and write output to a writer.
    ///
    /// This is the core sed execution loop. It reads lines (or NUL-delimited
    /// records in `-z` mode), applies the compiled commands, and writes the
    /// results. A `q`/`Q` stops processing; its exit code is not reported
    /// here (see [`run`](Self::run)).
    pub fn process_stream<'a, R: BufRead + 'a, W: Write>(
        &self,
        reader: R,
        writer: &mut W,
    ) -> Result<()> {
        self.process_named(reader, writer, "-")
    }

    /// Like [`process_stream`](Self::process_stream), but records the input
    /// file name so the `F` command can report it.
    fn process_named<'a, R: BufRead + 'a, W: Write>(
        &self,
        reader: R,
        writer: &mut W,
        filename: &str,
    ) -> Result<()> {
        let mut ctx = self.open_run(true)?;
        let mut input = Input::new(
            vec![Source::Reader(
                Box::new(reader),
                filename.to_string(),
                filename.as_bytes().to_vec(),
            )],
            self.delimiter(),
            ctx.stdin.clone(),
        );
        let mut out = Output::new(writer, self.delimiter(), self.unbuffered);
        self.process_input(&mut input, &mut out, &mut ctx)?;
        out.flush()?;
        Self::flush_wfiles(&mut ctx)?;
        Ok(())
    }

    /// Run the script over one input stream. Returns `Some(code)` if a
    /// `q`/`Q` stopped it.
    fn process_input<W: Write>(
        &self,
        input: &mut Input<'_>,
        out: &mut Output<W>,
        ctx: &mut RunCtx,
    ) -> Result<Option<i32>> {
        let mut state = State::new(self.commands.len());
        state.regexes = std::mem::take(&mut ctx.regexes);
        let result = self.process_lines(&mut state, input, out, ctx);
        ctx.regexes = state.regexes;
        result
    }

    fn process_lines<W: Write>(
        &self,
        state: &mut State,
        input: &mut Input<'_>,
        out: &mut Output<W>,
        ctx: &mut RunCtx,
    ) -> Result<Option<i32>> {
        // A `0,/re/` range is open before the first line, so its regex can
        // end it on line 1, and it doesn't depend on the command running
        // on line 1 (it may be in a block, or the line taken by `N`).
        for (slot, cmd) in state.range.iter_mut().zip(&self.commands) {
            if let CompiledAddressKind::Range(CompiledAddress::Line(0), _) = cmd.address.kind {
                *slot = RangeState::Active { end_line: None };
            }
        }
        // `R` files start over with each separate input (GNU rewinds them
        // per file under -s/-i); in one continuous stream this runs once.
        // The files stay open: a pipe, which can't be rewound, goes on, and
        // a file `-i` has replaced since keeps its old contents.
        for reader in ctx.r_readers.values_mut().flatten() {
            let _ = io::Seek::rewind(&mut reader.inner);
            reader.ended = false;
        }

        while let Some(line) = input.read_line()? {
            state.line_number += 1;
            // The `t` flag is reset whenever input is read (here and by
            // `n`/`N`), but not by a `D` restart (POSIX/GNU).
            state.last_sub_success = false;
            state.pattern_space = line.data;
            state.chomped = line.chomped;
            state.filename = line.filename;

            // Inner loop: allows `D` to re-run the script on the
            // remaining pattern space without reading a new input line.
            loop {
                match self.execute_all(state, input, out, ctx)? {
                    Flow::Delete => {
                        self.flush_appends(state, out)?;
                        break;
                    }
                    Flow::RestartScript => {
                        // GNU keeps the append queue: it is written at the
                        // next read (`n`/`N`) or end of cycle.
                        continue;
                    }
                    Flow::Quit { code, print } => {
                        if print {
                            if !self.quiet {
                                out.pattern(&state.pattern_space, state.chomped)?;
                            }
                            self.flush_appends(state, out)?;
                            // GNU's `q` ends the output with a delimiter even
                            // when the last input line had none (`Q` doesn't).
                            out.terminate()?;
                        }
                        return Ok(Some(code));
                    }
                    Flow::EndCycle | Flow::Continue | Flow::Jump(_) => {
                        if !self.quiet {
                            out.pattern(&state.pattern_space, state.chomped)?;
                        }
                        self.flush_appends(state, out)?;
                        break;
                    }
                }
            }
        }

        Ok(None)
    }

    fn execute_all<W: Write>(
        &self,
        state: &mut State,
        input: &mut Input<'_>,
        out: &mut Output<W>,
        ctx: &mut RunCtx,
    ) -> Result<Flow> {
        let mut pc: usize = 0;

        while pc < self.commands.len() {
            let cmd = &self.commands[pc];

            if let CompiledCommand::ScopeStart = cmd.command {
                if self.address_matches(&cmd.address, state, input, pc)? {
                    pc += 1;
                } else {
                    pc = self.matching_scope_end(pc) + 1;
                }
                continue;
            }
            if let CompiledCommand::ScopeEnd = cmd.command {
                pc += 1;
                continue;
            }

            if !self.address_matches(&cmd.address, state, input, pc)? {
                pc += 1;
                continue;
            }

            // `c` on a range prints its text once, at the end of the range.
            let in_open_range = matches!(cmd.address.kind, CompiledAddressKind::Range(..))
                && !cmd.address.negated
                && matches!(state.range[pc], RangeState::Active { .. });

            match self.execute_one(&cmd.command, in_open_range, state, input, out, ctx)? {
                Flow::Continue => pc += 1,
                Flow::Jump(target) => pc = target,
                flow => return Ok(flow),
            }
        }

        Ok(Flow::EndCycle)
    }

    /// The index of the `ScopeEnd` matching the `ScopeStart` at `start`.
    fn matching_scope_end(&self, start: usize) -> usize {
        let mut depth = 0usize;
        for (i, cmd) in self.commands.iter().enumerate().skip(start) {
            match cmd.command {
                CompiledCommand::ScopeStart => depth += 1,
                CompiledCommand::ScopeEnd => {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        self.commands.len()
    }

    /// Resolve a regex reference, recording it as the last regex used.
    fn regex(&self, r: RegexRef, state: &mut State) -> Result<&SedRegex> {
        let index = match r {
            Some(i) => i,
            None => state
                .regexes
                .last
                .ok_or_else(|| Error::Parse("no previous regular expression".into()))?,
        };
        state.regexes.last = Some(index);
        Ok(&self.regexes[index])
    }

    fn execute_one<W: Write>(
        &self,
        command: &CompiledCommand,
        in_open_range: bool,
        state: &mut State,
        input: &mut Input<'_>,
        out: &mut Output<W>,
        ctx: &mut RunCtx,
    ) -> Result<Flow> {
        match command {
            CompiledCommand::Substitute(sub) => {
                let regex = self.regex(sub.pattern, state)?;
                // An empty regex is only known now. GNU sed checks the group
                // references when an `s` first reuses a regex of an address
                // (it recompiles it then); in any other case a missing group
                // is empty.
                if let (None, Some(index)) = (sub.pattern, state.regexes.last) {
                    if regex.from_address && state.regexes.reused.insert(index) {
                        check_references(&sub.replacement, regex)?;
                    }
                }
                if let Some(result) = apply_substitution(
                    regex,
                    &state.pattern_space,
                    &sub.replacement,
                    sub.global,
                    sub.nth,
                ) {
                    state.pattern_space = result;
                    state.last_sub_success = true;
                    if sub.print_before_execute {
                        out.pattern(&state.pattern_space, state.chomped)?;
                    }
                    if sub.execute {
                        let output = run_shell(&state.pattern_space)?;
                        state.pattern_space = output;
                        // One trailing record delimiter (NUL with -z) goes.
                        if state.pattern_space.last() == Some(&self.delimiter()) {
                            state.pattern_space.pop();
                        }
                    }
                    if sub.print && !sub.print_before_execute {
                        out.pattern(&state.pattern_space, state.chomped)?;
                    }
                    if let Some(w) = sub.write_file {
                        self.write_to(ctx, w, out, &state.pattern_space, state.chomped)?;
                    }
                }
            }

            CompiledCommand::Transliterate(map) => {
                state.pattern_space = transliterate(&state.pattern_space, map);
            }

            CompiledCommand::Delete => return Ok(Flow::Delete),

            CompiledCommand::DeleteFirstLine => {
                let delimiter = self.delimiter();
                return match state.pattern_space.iter().position(|&b| b == delimiter) {
                    Some(pos) => {
                        state.pattern_space.drain(..=pos);
                        // Re-run the script on the remaining pattern space
                        // without reading a new input line
                        Ok(Flow::RestartScript)
                    }
                    // No newline: same as `d`
                    None => Ok(Flow::Delete),
                };
            }

            CompiledCommand::Print => {
                out.pattern(&state.pattern_space, state.chomped)?;
            }

            CompiledCommand::PrintFirstLine => {
                let delimiter = self.delimiter();
                match state.pattern_space.iter().position(|&b| b == delimiter) {
                    Some(pos) => out.line(&state.pattern_space[..pos])?,
                    None => out.pattern(&state.pattern_space, state.chomped)?,
                }
            }

            CompiledCommand::PrintLineNumber => {
                out.line(state.line_number.to_string().as_bytes())?;
            }

            CompiledCommand::List(width) => {
                let width = width.unwrap_or(self.line_length);
                let mut listed = list_escape(&state.pattern_space, width, self.delimiter());
                listed.push(b'$');
                out.line(&listed)?;
            }

            CompiledCommand::Next => {
                // Printed before looking for a next line, so at a terminal
                // it shows before sed waits for one.
                if !self.quiet {
                    out.pattern(&state.pattern_space, state.chomped)?;
                }
                // With no next line, quit without running the rest.
                if input.is_last()? {
                    return Ok(Flow::Delete);
                }
                self.flush_appends(state, out)?;
                self.read_next(state, input, false)?;
            }

            CompiledCommand::NextAppend => {
                if input.is_last()? {
                    // GNU prints the pattern space when `N` runs out of
                    // input; POSIX (and --posix) deletes it unprinted.
                    return Ok(if self.posix {
                        Flow::Delete
                    } else {
                        Flow::EndCycle
                    });
                }
                self.flush_appends(state, out)?;
                self.read_next(state, input, true)?;
            }

            CompiledCommand::HoldReplace => {
                state.hold_space.clone_from(&state.pattern_space);
                state.hold_chomped = state.chomped;
            }
            CompiledCommand::HoldAppend => {
                state.hold_space.push(self.delimiter());
                state.hold_space.extend_from_slice(&state.pattern_space);
                state.hold_chomped = state.chomped;
            }
            CompiledCommand::GetReplace => {
                state.pattern_space.clone_from(&state.hold_space);
                state.chomped = state.hold_chomped;
            }
            CompiledCommand::GetAppend => {
                state.pattern_space.push(self.delimiter());
                state.pattern_space.extend_from_slice(&state.hold_space);
                state.chomped = state.hold_chomped;
            }
            CompiledCommand::Exchange => {
                std::mem::swap(&mut state.pattern_space, &mut state.hold_space);
                std::mem::swap(&mut state.chomped, &mut state.hold_chomped);
            }

            CompiledCommand::Append(text) => {
                state.append_queue.push(Appended::Text(text.clone()));
            }
            CompiledCommand::Insert(text) => {
                out.text(text)?;
            }
            CompiledCommand::Change(text) => {
                // On a range the text replaces the whole range, so it is
                // printed once, when the range ends.
                if !in_open_range {
                    out.text(text)?;
                }
                return Ok(Flow::Delete);
            }

            CompiledCommand::Branch(target) => {
                return Ok(branch(*target));
            }
            CompiledCommand::BranchIfSub(target) => {
                if state.last_sub_success {
                    state.last_sub_success = false;
                    return Ok(branch(*target));
                }
            }
            CompiledCommand::BranchIfNotSub(target) => {
                if !state.last_sub_success {
                    return Ok(branch(*target));
                }
                state.last_sub_success = false;
            }

            CompiledCommand::ReadFile(path) => {
                state.append_queue.push(Appended::File(path.clone()));
            }
            CompiledCommand::InsertFile(path) => write_file_to(path, out)?,
            CompiledCommand::WriteFile(w) => {
                self.write_to(ctx, *w, out, &state.pattern_space, state.chomped)?;
            }
            CompiledCommand::WriteFirstLine(w) => {
                // `W`: write only the first line of the pattern space.
                let delimiter = self.delimiter();
                match state.pattern_space.iter().position(|&b| b == delimiter) {
                    Some(pos) => self.write_to(ctx, *w, out, &state.pattern_space[..pos], true)?,
                    None => self.write_to(ctx, *w, out, &state.pattern_space, state.chomped)?,
                }
            }
            CompiledCommand::ReadLine(path) => {
                // `R`: queue the file's next line; at its end, nothing.
                let line = if path.as_os_str() == DEV_STDIN {
                    input.read_stdin().map_err(|e| read_error(path, &e))?
                } else if let Some(Some(reader)) = ctx.r_readers.get_mut(path) {
                    reader
                        .read_line(self.delimiter())
                        .map_err(|e| read_error(path, &e))?
                } else {
                    None
                };
                if let Some((line, chomped)) = line {
                    state.append_queue.push(Appended::Line(line, chomped));
                }
            }
            CompiledCommand::PrintFileName => {
                out.line(&state.filename)?;
            }
            CompiledCommand::Execute(cmd) => match cmd {
                // `e command`: send the output to the stream as-is.
                Some(c) => {
                    let output = run_shell(&raw::encode(c))?;
                    out.raw(&output)?;
                }
                // `e` with no argument: replace the pattern space with the
                // output of running it, dropping one trailing delimiter.
                None => {
                    let mut output = run_shell(&state.pattern_space)?;
                    if output.last() == Some(&self.delimiter()) {
                        output.pop();
                    }
                    state.pattern_space = output;
                    // The output is a whole line now: GNU ends it with the
                    // delimiter even if the input line had none.
                    state.chomped = true;
                }
            },

            CompiledCommand::Quit(code) => {
                return Ok(Flow::Quit {
                    code: *code,
                    print: true,
                });
            }
            CompiledCommand::QuitNoprint(code) => {
                return Ok(Flow::Quit {
                    code: *code,
                    print: false,
                });
            }
            CompiledCommand::ClearPattern => {
                state.pattern_space.clear();
            }

            CompiledCommand::Noop | CompiledCommand::ScopeStart | CompiledCommand::ScopeEnd => {}
        }

        Ok(Flow::Continue)
    }

    /// Read the next line for `n` (replace) or `N` (append). The caller has
    /// checked that there is one.
    fn read_next(&self, state: &mut State, input: &mut Input<'_>, append: bool) -> Result<()> {
        if let Some(line) = input.read_line()? {
            state.line_number += 1;
            state.last_sub_success = false;
            state.chomped = line.chomped;
            state.filename = line.filename;
            if append {
                // Lines in the pattern space are joined by the record
                // delimiter: NUL with -z, as in GNU sed.
                state.pattern_space.push(self.delimiter());
                state.pattern_space.extend_from_slice(&line.data);
            } else {
                state.pattern_space = line.data;
            }
        }
        Ok(())
    }

    fn write_to<W: Write>(
        &self,
        ctx: &mut RunCtx,
        index: usize,
        out: &mut Output<W>,
        data: &[u8],
        chomped: bool,
    ) -> Result<()> {
        let w = &mut ctx.wfiles[index];
        if ctx.wfile_is_stdout[index] {
            // The same stream, but GNU tracks a missing final newline apart
            // for each: `printf b | sed 'w /dev/stdout'` writes `bb`.
            std::mem::swap(&mut out.missing_newline, &mut w.missing_newline);
            let written = out.pattern(data, chomped);
            std::mem::swap(&mut out.missing_newline, &mut w.missing_newline);
            written?;
        } else {
            w.pattern(data, chomped)?;
        }
        Ok(())
    }

    fn address_matches(
        &self,
        addr: &CompiledAddressRange,
        state: &mut State,
        input: &mut Input<'_>,
        cmd_index: usize,
    ) -> Result<bool> {
        let raw = match &addr.kind {
            CompiledAddressKind::None => true,
            CompiledAddressKind::Single(a) => self.addr_matches_line(a, state, input)?,
            CompiledAddressKind::Range(start, end) => {
                match state.range[cmd_index] {
                    RangeState::Active { end_line } => {
                        // In the range; see whether this line ends it.
                        let (ends, matched) = match (end, end_line) {
                            // `addr1,+N`: the cycle that reaches or passes
                            // the last line (via `N`) is still selected (GNU).
                            (_, Some(last)) => (state.line_number >= last, true),
                            // A line number we have already passed (via
                            // `N`) ends the range without matching.
                            (CompiledAddress::Line(n), _) => {
                                (state.line_number >= *n, state.line_number <= *n)
                            }
                            (e, _) => (self.addr_matches_line(e, state, input)?, true),
                        };
                        if ends {
                            state.range[cmd_index] = Self::range_after_end(start);
                        }
                        matched
                    }
                    RangeState::Closed => false,
                    RangeState::Inactive => {
                        let line = state.line_number;
                        let starts = match start {
                            // A line-number start skipped by `n`/`N` still
                            // starts the range on the cycle that passes it,
                            // unless a line-number end has been passed too
                            // (GNU: `N;N;2,3d` deletes lines 1-3).
                            CompiledAddress::Line(n) if *n > 0 && line > *n => match end {
                                CompiledAddress::Line(m) => line <= *m,
                                _ => true,
                            },
                            _ => self.addr_matches_line(start, state, input)?,
                        };
                        if !starts {
                            if let CompiledAddress::Line(n) = start {
                                if line > *n {
                                    // Passed for good.
                                    state.range[cmd_index] = RangeState::Closed;
                                }
                            }
                            false
                        } else {
                            // Per POSIX the end address is not checked on the
                            // start line, except that a line-number end at or
                            // before it closes the range at once.
                            let one_line = match end {
                                CompiledAddress::Line(n) => *n <= line,
                                CompiledAddress::Following(0) => true,
                                // A `$` end on the last line: nothing more to
                                // wait for, so `c` prints its text (GNU).
                                CompiledAddress::Last => input.is_last()?,
                                // `addr1,~N` ends at the *next* multiple of N,
                                // even if addr1 is one (GNU: `4,~4` is 4-8).
                                CompiledAddress::MultipleOf(n) => *n == 0,
                                // `addr1,first~step` is checked at once (GNU:
                                // `2,0~2` is line 2).
                                CompiledAddress::Step { .. } => {
                                    self.addr_matches_line(end, state, input)?
                                }
                                _ => false,
                            };
                            if one_line {
                                state.range[cmd_index] = Self::range_after_end(start);
                            } else {
                                let end_line = match end {
                                    CompiledAddress::Following(n) => Some(line.saturating_add(*n)),
                                    // The next multiple of N after this line, so
                                    // a multiple skipped by `n`/`N` still ends
                                    // the range (GNU).
                                    CompiledAddress::MultipleOf(n) => {
                                        Some((line / n).saturating_add(1).saturating_mul(*n))
                                    }
                                    _ => None,
                                };
                                state.range[cmd_index] = RangeState::Active { end_line };
                            }
                            true
                        }
                    }
                }
            }
        };

        Ok(if addr.negated { !raw } else { raw })
    }

    /// The state of a range once it ends: one that starts at a line number
    /// can't start again (its line has passed); others can.
    fn range_after_end(start: &CompiledAddress) -> RangeState {
        if matches!(start, CompiledAddress::Line(_)) {
            RangeState::Closed
        } else {
            RangeState::Inactive
        }
    }

    fn addr_matches_line(
        &self,
        addr: &CompiledAddress,
        state: &mut State,
        input: &mut Input<'_>,
    ) -> Result<bool> {
        Ok(match addr {
            CompiledAddress::Line(n) => state.line_number == *n,
            CompiledAddress::Last => input.is_last()?,
            CompiledAddress::Regex(r) => {
                let re = self.regex(*r, state)?;
                re.is_match(&state.pattern_space)
            }
            CompiledAddress::Step { first, step } => {
                state.line_number >= *first && (state.line_number - first) % step == 0
            }
            // Only valid as the end of a range, which is handled above.
            CompiledAddress::Following(_) | CompiledAddress::MultipleOf(_) => false,
        })
    }

    fn flush_appends<W: Write>(&self, state: &mut State, out: &mut Output<W>) -> Result<()> {
        for item in state.append_queue.drain(..) {
            match item {
                Appended::Text(text) => out.raw(&text)?,
                Appended::Line(line, true) => out.line(&line)?,
                // As read: GNU adds no delimiter, now or before what follows.
                Appended::Line(line, false) => out.raw(&line)?,
                // A file that can't be opened is ignored (POSIX), though GNU
                // still ends an unterminated last line.
                Appended::File(path) => {
                    out.terminate()?;
                    write_file_to(&path, out)?;
                }
            }
        }
        Ok(())
    }
}

fn branch(target: Option<usize>) -> Flow {
    match target {
        Some(t) => Flow::Jump(t),
        None => Flow::EndCycle,
    }
}

/// Copy a file for `r`. A missing one is skipped, but one that can't be read,
/// such as a directory, is an error.
fn write_file_to<W: Write>(path: &Path, out: &mut Output<W>) -> Result<()> {
    if let Ok(mut file) = fs::File::open(path) {
        let mut content = Vec::new();
        file.read_to_end(&mut content)
            .map_err(|e| read_error(path, &e))?;
        out.raw(&content)?;
    }
    Ok(())
}

/// The exit status: 2 if an input file couldn't be read (GNU reports that
/// even when the script then quits with a code of its own), else the `q`
/// or `Q` code, else 0.
fn exit_status(quit: Option<i32>, bad_input: bool) -> i32 {
    if bad_input { 2 } else { quit.unwrap_or(0) }
}

/// Run `command` with `sh -c` and return its standard output. A command ends
/// at a NUL byte, as the C string GNU sed hands to `popen` does.
fn run_shell(command: &[u8]) -> Result<Vec<u8>> {
    let command = command.split(|&b| b == 0).next().unwrap_or_default();
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        cmd.arg(std::ffi::OsStr::from_bytes(command));
    }
    #[cfg(not(unix))]
    {
        cmd.arg(String::from_utf8_lossy(command).into_owned());
    }
    // The command shares sed's stdin and stderr, as with GNU's popen.
    Ok(cmd
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .output()?
        .stdout)
}

/// The backup name for `target`: `suffix` with each `*` replaced by the
/// path as it was given, or, without a `*`, the path followed by `suffix`.
/// Built from bytes, so names that aren't UTF-8 survive.
fn backup_name(target: &Path, suffix: &std::ffi::OsStr) -> PathBuf {
    let target = raw::path_bytes(target);
    let suffix = raw::path_bytes(Path::new(suffix));
    let name = if suffix.contains(&b'*') {
        suffix
            .split(|&b| b == b'*')
            .collect::<Vec<_>>()
            .join(&target[..])
    } else {
        [target, suffix].concat()
    };
    raw::path_from_bytes(name)
}

/// Give the temporary file the original's permissions and, where
/// possible, owner (adapted from sd's atomic write).
fn copy_owner_and_mode(path: &Path, original: &fs::File, metadata: &fs::Metadata, file: &fs::File) {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut permissions = metadata.permissions();
    // Owner first: on Linux a chown clears the setuid and setgid bits, so
    // setting the mode afterwards keeps them (as GNU sed does).
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
        let (uid, gid) = (metadata.uid(), metadata.gid());
        // Only root can give a file away, but its owner can give it to any
        // group they are in.
        if fchown(file, Some(uid), Some(gid)).is_err() {
            let _ = fchown(file, None, Some(gid));
        }
        // Don't let another owner or group have what was meant for the
        // original one: the group's members were among "others" before.
        let (new_uid, new_gid) = file
            .metadata()
            .map_or((None, None), |m| (Some(m.uid()), Some(m.gid())));
        let mut mode = permissions.mode();
        if new_uid != Some(uid) {
            mode &= !0o4000;
        }
        if new_gid != Some(gid) {
            mode &= !0o2070 | ((mode & 0o007) << 3);
        }
        permissions.set_mode(mode);
    }
    // The list before the mode: with one, the mode's group bits are its mask.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Err((e, group)) = copy_acl(original, file) {
        use std::os::unix::fs::PermissionsExt;
        // Edit the file all the same, as GNU sed does, but don't let the
        // mask become permissions the group didn't have.
        warn(format_args!(
            "preserving permissions for {}: {}",
            path.display(),
            strerror(&e)
        ));
        permissions.set_mode(permissions.mode() & (!0o070 | (group << 3)));
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = (path, original);
    file.set_permissions(permissions).ok();
}

/// Give `to` the POSIX access control list of `from`, or none if `from` has
/// none (a new file may have got one from its directory). An error comes with
/// the permission bits the list gives the owning group.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn copy_acl(from: &fs::File, to: &fs::File) -> std::result::Result<(), (io::Error, u32)> {
    use rustix::fs::{XattrFlags, fgetxattr, fremovexattr, fsetxattr};
    use rustix::io::Errno;

    const ACL: &str = "system.posix_acl_access";
    // The kernel's limit for any attribute is 64 KiB.
    let mut acl = vec![0u8; 1 << 16];
    match fgetxattr(from, ACL, &mut acl[..]) {
        Ok(len) => fsetxattr(to, ACL, &acl[..len], XattrFlags::empty())
            .map_err(|e| (e.into(), group_permissions(&acl[..len]))),
        Err(Errno::NODATA) => match fremovexattr(to, ACL) {
            Ok(()) | Err(Errno::NODATA | Errno::OPNOTSUPP) => Ok(()),
            // The mode, set next, limits what is left of the list.
            Err(e) => Err((e.into(), 0o7)),
        },
        // No lists on this file system.
        Err(Errno::OPNOTSUPP | Errno::NOSYS) => Ok(()),
        Err(e) => Err((e.into(), 0)),
    }
}

/// The owning group's permission bits in an access control list, as Linux
/// stores it: a 4-byte version, then entries of a 2-byte tag, 2-byte
/// permissions and a 4-byte ID, all little-endian.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn group_permissions(acl: &[u8]) -> u32 {
    const OWNING_GROUP: [u8; 2] = [0x04, 0];
    acl.get(4..)
        .unwrap_or_default()
        .chunks_exact(8)
        .find(|entry| entry[..2] == OWNING_GROUP)
        .map_or(0, |entry| u32::from(entry[2] & 0o7))
}

/// The file a symbolic link leads to, for `--follow-symlinks`. As in GNU
/// sed only the last component is followed, and the result is the name `F`
/// prints: `d/link` to `../a` is `d/../a`.
fn follow_symlink(path: &Path) -> Result<PathBuf> {
    // Linux gives up after as many.
    const MAX_LINKS: usize = 40;
    let fail = |path: &Path, e: &io::Error| {
        let (path, e) = (path.display(), strerror(e));
        Error::Fatal(format!("couldn't readlink {path}: {e}"))
    };
    let mut current = path.to_path_buf();
    for _ in 0..=MAX_LINKS {
        let metadata = fs::symlink_metadata(&current).map_err(|e| fail(&current, &e))?;
        if !metadata.file_type().is_symlink() {
            return Ok(current);
        }
        let target = fs::read_link(&current).map_err(|e| fail(&current, &e))?;
        // An absolute target replaces the whole path.
        current = current.parent().unwrap_or(Path::new("")).join(target);
    }
    Err(Error::Fatal(format!(
        "couldn't follow symlink {}: Too many levels of symbolic links",
        path.display()
    )))
}

// ---------------------------------------------------------------------------
// Input: one continuous stream over several files
// ---------------------------------------------------------------------------

/// The `R` file that means sed's own standard input.
const DEV_STDIN: &str = "/dev/stdin";

enum Source<'r> {
    Stdin,
    /// A file, and whether to follow a symbolic link by name
    /// (`--follow-symlinks`).
    Path(PathBuf, bool),
    /// A reader, its name for messages, and its name for `F` (as bytes).
    Reader(Box<dyn BufRead + 'r>, String, Vec<u8>),
}

struct Line {
    data: Vec<u8>,
    /// The line ended with the delimiter (only the very last one may not).
    chomped: bool,
    filename: Vec<u8>,
}

/// A raw line: its bytes (without the delimiter), whether it had the
/// delimiter, and the name of its file as bytes (for `F`).
type RawLine = (Vec<u8>, bool, Vec<u8>);

/// An open input: the reader, its name for messages, and its name as
/// bytes for `F`.
type OpenInput<'r> = (Reader<'r>, String, Vec<u8>);

/// `w /dev/stdin`: as in GNU sed, an error once something is written.
struct StdinWriter;

impl Write for StdinWriter {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("couldn't write to /dev/stdin"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A reader that isn't read again once it has ended, like a C stream, so one
/// Ctrl-D is enough at a terminal.
struct Ending<R> {
    inner: R,
    /// Something has been read from it.
    started: bool,
    ended: bool,
}

impl<R: BufRead> Ending<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            started: false,
            ended: false,
        }
    }

    /// The next line, with whether it had the delimiter; `None` at the end.
    fn read_line(&mut self, delimiter: u8) -> io::Result<Option<(Vec<u8>, bool)>> {
        if self.ended {
            return Ok(None);
        }
        let mut line = Vec::new();
        let result = self.inner.read_until(delimiter, &mut line);
        self.started |= !line.is_empty();
        result?;
        let chomped = line.last() == Some(&delimiter);
        if chomped {
            line.pop();
        } else {
            self.ended = true;
            if line.is_empty() {
                return Ok(None);
            }
        }
        Ok(Some((line, chomped)))
    }

    /// Whether there is more to read, found without using any of it. An
    /// error counts as no: reading on meets it again.
    fn has_more(&mut self) -> bool {
        while !self.ended {
            match self.inner.fill_buf() {
                Ok([]) => self.ended = true,
                Ok(_) => {
                    self.started = true;
                    return true;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        false
    }
}

/// The reader of an open input.
enum Reader<'r> {
    Boxed(Ending<Box<dyn BufRead + 'r>>),
    Stdin(Stdin),
}

impl Reader<'_> {
    fn read_line(&mut self, delimiter: u8) -> io::Result<Option<(Vec<u8>, bool)>> {
        match self {
            Reader::Boxed(r) => r.read_line(delimiter),
            Reader::Stdin(r) => r.0.borrow_mut().open()?.read_line(delimiter),
        }
    }

    fn has_more(&mut self) -> bool {
        match self {
            Reader::Boxed(r) => r.has_more(),
            Reader::Stdin(r) => r.0.borrow_mut().open().is_ok_and(Ending::has_more),
        }
    }

    /// Whether anything has been read from it yet.
    fn started(&self) -> bool {
        match self {
            Reader::Boxed(r) => r.started,
            Reader::Stdin(r) => r.0.borrow().reader.as_ref().is_some_and(|r| r.started),
        }
    }
}

/// Standard input, shared by the `-` operand and `R /dev/stdin`, so that
/// each line goes to only one of them, as in GNU sed. Opened when first
/// read.
#[derive(Clone)]
struct Stdin(Rc<RefCell<StdinState>>);

struct StdinState {
    reader: Option<Ending<io::BufReader<StdinFile>>>,
    /// `-u`: read a byte at a time.
    unbuffered: bool,
    /// Bytes taken from the reader but not used in the end.
    unused: usize,
}

/// On Unix stdin is read through a duplicate of fd 0, which shares its file
/// offset, so sed can put a seekable stdin back after the last line it used,
/// as GNU sed does (`(sed 1q; cat) < file`). With `-u` it is read a byte at
/// a time, so even a pipe isn't read past the lines used
/// (`printf 'a\nb\n' | (sed -u 1q; cat)`).
#[cfg(unix)]
type StdinFile = fs::File;
#[cfg(not(unix))]
type StdinFile = io::Stdin;

#[cfg(unix)]
fn open_stdin() -> io::Result<StdinFile> {
    use std::os::fd::AsFd;
    Ok(io::stdin().as_fd().try_clone_to_owned()?.into())
}

#[cfg(not(unix))]
fn open_stdin() -> io::Result<StdinFile> {
    Ok(io::stdin())
}

impl Stdin {
    fn new(unbuffered: bool) -> Self {
        Self(Rc::new(RefCell::new(StdinState {
            reader: None,
            unbuffered,
            unused: 0,
        })))
    }

    /// For another `-` operand: at a terminal there may be more input after
    /// a Ctrl-D.
    fn reopen(&self) {
        if let Some(reader) = &mut self.0.borrow_mut().reader {
            reader.ended = false;
        }
    }
}

impl StdinState {
    fn open(&mut self) -> io::Result<&mut Ending<io::BufReader<StdinFile>>> {
        let capacity = if self.unbuffered { 1 } else { 64 * 1024 };
        Ok(match &mut self.reader {
            Some(reader) => reader,
            none => none.insert(Ending::new(io::BufReader::with_capacity(
                capacity,
                open_stdin()?,
            ))),
        })
    }
}

#[cfg(unix)]
impl Drop for StdinState {
    /// Give back the part of standard input that was read but not used. This
    /// only works when stdin is seekable; on a pipe the seek fails and
    /// nothing happens.
    fn drop(&mut self) {
        if let Some(reader) = &mut self.reader {
            let unused = self.unused + reader.inner.buffer().len();
            if unused > 0 {
                let back = i64::try_from(unused).unwrap_or(i64::MAX);
                let _ = io::Seek::seek(reader.inner.get_mut(), io::SeekFrom::Current(-back));
            }
        }
    }
}

/// Reads lines from a list of sources as one stream, one line ahead, so
/// the `$` address can tell the last line even when the files after it are
/// empty or missing.
struct Input<'r> {
    sources: std::collections::VecDeque<Source<'r>>,
    current: Option<OpenInput<'r>>,
    /// A line read ahead by `is_last`.
    lookahead: Option<RawLine>,
    delimiter: u8,
    stdin: Stdin,
    /// An input file could not be opened (exit status 2).
    bad_input: bool,
}

impl Drop for Input<'_> {
    /// A line read ahead from standard input wasn't used. It comes from the
    /// open input: the reader moves on only at the end of this one.
    fn drop(&mut self) {
        if let (Some((Reader::Stdin(stdin), _, _)), Some((data, chomped, _))) =
            (&self.current, &self.lookahead)
        {
            stdin.0.borrow_mut().unused += data.len() + usize::from(*chomped);
        }
    }
}

impl<'r> Input<'r> {
    fn new(sources: Vec<Source<'r>>, delimiter: u8, stdin: Stdin) -> Self {
        Self {
            sources: sources.into(),
            current: None,
            lookahead: None,
            delimiter,
            stdin,
            bad_input: false,
        }
    }

    /// The next line of standard input for `R /dev/stdin`, with whether it
    /// had the delimiter.
    fn read_stdin(&mut self) -> io::Result<Option<(Vec<u8>, bool)>> {
        if let Some((Reader::Stdin(_), _, _)) = self.current {
            if let Some((data, chomped, _)) = self.lookahead.take() {
                return Ok(Some((data, chomped)));
            }
        }
        self.stdin.0.borrow_mut().open()?.read_line(self.delimiter)
    }

    /// The next raw line from whichever source still has one.
    ///
    /// `probing` is set when the line is only read ahead to answer "is this
    /// the last line?" (`$`, `n`, `N`). As in GNU sed, a source that can't
    /// be read at all (a directory) then counts as empty instead of ending
    /// the run. An error part way through one is never passed over: `-i`
    /// would replace the file with what was read so far.
    fn fetch(&mut self, probing: bool) -> Result<Option<RawLine>> {
        loop {
            if let Some((reader, name, name_bytes)) = &mut self.current {
                let line = match reader.read_line(self.delimiter) {
                    Ok(line) => line,
                    Err(_) if probing && !reader.started() => None,
                    Err(e) => {
                        return Err(Error::Fatal(format!(
                            "read error on {name}: {}",
                            strerror(&e)
                        )));
                    }
                };
                if let Some((data, chomped)) = line {
                    return Ok(Some((data, chomped, name_bytes.clone())));
                }
                self.current = None;
            }
            match self.sources.pop_front() {
                None => return Ok(None),
                Some(Source::Stdin) => {
                    self.stdin.reopen();
                    self.current =
                        Some((Reader::Stdin(self.stdin.clone()), "-".into(), b"-".to_vec()));
                }
                Some(Source::Reader(reader, name, bytes)) => {
                    self.current = Some((Reader::Boxed(Ending::new(reader)), name, bytes));
                }
                Some(Source::Path(path, true)) => {
                    self.sources
                        .push_front(Source::Path(follow_symlink(&path)?, false));
                }
                Some(Source::Path(path, false)) => match fs::File::open(&path) {
                    Ok(file) => {
                        self.current = Some((
                            Reader::Boxed(Ending::new(Box::new(io::BufReader::new(file)))),
                            path.display().to_string(),
                            raw::path_bytes(&path),
                        ));
                    }
                    Err(e) => {
                        warn(format_args!(
                            "can't read {}: {}",
                            path.display(),
                            strerror(&e)
                        ));
                        self.bad_input = true;
                    }
                },
            }
        }
    }

    fn read_line(&mut self) -> Result<Option<Line>> {
        let next = match self.lookahead.take() {
            Some(line) => Some(line),
            None => self.fetch(false)?,
        };
        Ok(next.map(|(data, chomped, filename)| Line {
            data,
            chomped,
            filename,
        }))
    }

    /// Whether the line just read is the last one. Reads ahead only when
    /// asked, so later files are opened (and their errors reported) only
    /// when the script needs to know, as in GNU sed.
    fn is_last(&mut self) -> Result<bool> {
        if self.lookahead.is_none() {
            // Only the next byte is needed while this file goes on: with
            // `-u` no more than that is taken from a pipe.
            let current = self.current.as_mut();
            if current.is_some_and(|(reader, _, _)| reader.has_more()) {
                return Ok(false);
            }
            self.lookahead = self.fetch(true)?;
        }
        Ok(self.lookahead.is_none())
    }
}

// ---------------------------------------------------------------------------
// Substitution (inspired by sd's replacer)
// ---------------------------------------------------------------------------

/// One piece of a pre-compiled `s///` replacement: literal text (with
/// escapes already decoded), a capture-group reference (`&` is group 0),
/// or a GNU case-conversion escape.
enum ReplacePart {
    Literal(Vec<u8>),
    Group(usize),
    Case(CaseOp),
}

#[derive(Clone, Copy, PartialEq)]
enum CaseOp {
    /// `\U`: upper-case until `\E` or `\L`
    Upper,
    /// `\L`: lower-case until `\E` or `\U`
    Lower,
    /// `\u`: upper-case the next character
    UpperNext,
    /// `\l`: lower-case the next character
    LowerNext,
    /// `\E`: stop case conversion
    End,
}

/// Push the UTF-8 encoding of a numeric escape value. Values up to 0xFF
/// are single bytes, as in GNU sed.
fn push_value_bytes(out: &mut Vec<u8>, v: u32) {
    if v <= 0xFF {
        out.push(v as u8);
    } else if let Some(ch) = char::from_u32(v) {
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
}

/// Pre-compile a sed-style replacement string into parts, decoding
/// escapes once at script-compile time.
///
/// Handles:
///   &        → whole match ($0)
///   \0..\9   → numbered capture group (`\0` is the whole match)
///   \n \t \r → newline / tab / carriage return
///   \a \f \v → BEL / form feed / vertical tab
///   \cX      → control-X
///   \xHH     → byte with hex value HH
///   \oNNN    → byte with octal value NNN
///   \dNNN    → byte with decimal value NNN
///   \L \U    → lower-/upper-case until \E (GNU)
///   \l \u    → lower-/upper-case the next character (GNU)
///   \E       → end \L / \U
///   \X       → X, for any other character (so `\\` and `\&` are literal)
fn compile_replacement(replacement: &str) -> Result<Vec<ReplacePart>> {
    let chars: Vec<char> = replacement.chars().collect();
    let mut parts = Vec::new();
    let mut lit: Vec<u8> = Vec::new();
    let mut i = 0;
    let flush = |lit: &mut Vec<u8>, parts: &mut Vec<ReplacePart>| {
        if !lit.is_empty() {
            parts.push(ReplacePart::Literal(std::mem::take(lit)));
        }
    };
    let mut buf = [0u8; 4];
    while i < chars.len() {
        let c = chars[i];
        if c == '&' {
            flush(&mut lit, &mut parts);
            parts.push(ReplacePart::Group(0));
            i += 1;
            continue;
        }
        if c != '\\' {
            raw::push_char(&mut lit, c);
            i += 1;
            continue;
        }
        let Some(&next) = chars.get(i + 1) else {
            lit.push(b'\\');
            break;
        };
        i += 2;
        let case = match next {
            'U' => Some(CaseOp::Upper),
            'L' => Some(CaseOp::Lower),
            'u' => Some(CaseOp::UpperNext),
            'l' => Some(CaseOp::LowerNext),
            'E' => Some(CaseOp::End),
            _ => None,
        };
        if let Some(op) = case {
            flush(&mut lit, &mut parts);
            parts.push(ReplacePart::Case(op));
            continue;
        }
        match next {
            '0'..='9' => {
                flush(&mut lit, &mut parts);
                parts.push(ReplacePart::Group((next as u8 - b'0') as usize));
            }
            'n' => lit.push(b'\n'),
            't' => lit.push(b'\t'),
            'r' => lit.push(b'\r'),
            'a' => lit.push(0x07),
            'f' => lit.push(0x0C),
            'v' => lit.push(0x0B),
            'c' => match parse_control(&chars, &mut i).map_err(Error::Parse)? {
                Some(v) => push_value_bytes(&mut lit, v),
                // A `\c` ending the replacement is a backslash (GNU).
                None if i >= chars.len() => lit.push(b'\\'),
                None => lit.push(b'c'),
            },
            'x' | 'o' | 'd' => match parse_escape_value(next, &chars, &mut i) {
                Some(v) => push_value_bytes(&mut lit, v),
                None => lit.extend_from_slice(next.encode_utf8(&mut buf).as_bytes()),
            },
            // Any other escaped character stands for itself.
            other => raw::push_char(&mut lit, other),
        }
    }
    flush(&mut lit, &mut parts);
    Ok(parts)
}

/// Whether `pos` falls inside a valid multibyte UTF-8 character of `text`
/// (after its first byte).
fn inside_utf8_char(text: &[u8], pos: usize) -> bool {
    // Look back up to three continuation bytes for a lead byte whose
    // character, if valid, spans `pos`.
    for back in 1..=3 {
        let Some(start) = pos.checked_sub(back) else {
            return false;
        };
        let b = text[start];
        if b & 0xC0 != 0x80 {
            let chunk = &text[start..(start + 4).min(text.len())];
            let valid = match std::str::from_utf8(chunk) {
                Ok(s) => s,
                Err(e) => std::str::from_utf8(&chunk[..e.valid_up_to()]).unwrap_or_default(),
            };
            return valid
                .chars()
                .next()
                .is_some_and(|c| start + c.len_utf8() > pos);
        }
    }
    false
}

/// The first position from `pos` on that isn't inside a UTF-8 character.
fn next_char_start(text: &[u8], mut pos: usize) -> usize {
    while inside_utf8_char(text, pos) {
        pos += 1;
    }
    pos
}

/// Apply a sed-style substitution. Returns the new pattern space, or
/// `None` if nothing was replaced.
fn apply_substitution(
    regex: &SedRegex,
    text: &[u8],
    replacement: &[ReplacePart],
    global: bool,
    nth: Option<usize>,
) -> Option<Vec<u8>> {
    let mut result = Vec::with_capacity(text.len());
    let mut last_end = 0;
    let mut match_count: usize = 0;
    let mut made_substitution = false;
    let mut search_from = 0;
    let mut prev_end = None;

    while let Some(captures) = regex.captures_at(text, search_from) {
        let whole = captures.get(0).expect("group 0 always participates");
        // An empty match right after the previous match is not a new one
        // (POSIX/GNU: `s/a*/x/g` on `baaac` gives `xbxcx`).
        if whole.is_empty() && prev_end == Some(whole.end()) {
            search_from = whole.end() + 1;
            if search_from > text.len() {
                break;
            }
            continue;
        }
        search_from = whole.end();
        prev_end = Some(whole.end());
        match_count += 1;

        let should_replace = match nth {
            // `s///Ng` replaces the Nth match and every match after it;
            // `s///N` (no g) replaces only the Nth.
            Some(n) => match_count == n || (global && match_count > n),
            None => global || match_count == 1,
        };

        if should_replace {
            result.extend_from_slice(&text[last_end..whole.start()]);
            apply_sed_replacement(&captures, replacement, &mut result);
            last_end = whole.end();
            made_substitution = true;
            if !global {
                break;
            }
        }
    }

    if !made_substitution {
        return None;
    }
    result.extend_from_slice(&text[last_end..]);
    Some(result)
}

/// Case-conversion state while rendering a replacement.
#[derive(Default)]
struct CaseState {
    /// `\U` or `\L` in effect
    mode: Option<CaseOp>,
    /// `\u` or `\l` pending for the next character
    once: Option<CaseOp>,
}

/// The one-character (simple) case mapping, as towupper/towlower give it:
/// the full mapping if it is one character; otherwise the few characters
/// with a different simple mapping (`İ` lowercases to `i`, Greek letters
/// with iota subscript uppercase to their titlecase forms); otherwise none,
/// so `ß` stays `ß` rather than becoming `SS`.
fn simple_case(c: char, upper: bool) -> char {
    let mut full = if upper {
        either(c.to_uppercase())
    } else {
        either(c.to_lowercase())
    };
    let first = full.next().unwrap_or(c);
    if full.next().is_none() {
        return first;
    }
    let cp = c as u32;
    let mapped = match (upper, cp) {
        (false, 0x130) => 0x69,
        (true, 0x1F80..=0x1F87 | 0x1F90..=0x1F97 | 0x1FA0..=0x1FA7) => cp + 8,
        (true, 0x1FB3 | 0x1FC3 | 0x1FF3) => cp + 9,
        _ => cp,
    };
    char::from_u32(mapped).unwrap_or(c)
}

fn either(it: impl Iterator<Item = char>) -> std::vec::IntoIter<char> {
    it.collect::<Vec<_>>().into_iter()
}

impl CaseState {
    fn push(&mut self, out: &mut Vec<u8>, bytes: &[u8]) {
        if self.mode.is_none() && self.once.is_none() {
            out.extend_from_slice(bytes);
            return;
        }
        for chunk in bytes.utf8_chunks() {
            for c in chunk.valid().chars() {
                let op = self.once.take().or(self.mode);
                let mut buf = [0u8; 4];
                match op {
                    // GNU maps one character to one (towupper/towlower):
                    // a character whose case mapping is longer, like `ß`
                    // to `SS`, stays as it is.
                    Some(CaseOp::Upper | CaseOp::UpperNext) => {
                        let u = simple_case(c, true);
                        out.extend_from_slice(u.encode_utf8(&mut buf).as_bytes());
                    }
                    Some(CaseOp::Lower | CaseOp::LowerNext) => {
                        let l = simple_case(c, false);
                        out.extend_from_slice(l.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes()),
                }
            }
            if !chunk.invalid().is_empty() {
                // Such a byte has no case, but counts as the next character.
                self.once = None;
                out.extend_from_slice(chunk.invalid());
            }
        }
    }
}

/// Render a pre-compiled replacement against a match's captures.
fn apply_sed_replacement(captures: &Captures, parts: &[ReplacePart], output: &mut Vec<u8>) {
    let mut case = CaseState::default();
    for part in parts {
        match part {
            ReplacePart::Literal(s) => case.push(output, s),
            ReplacePart::Group(n) => {
                if let Some(m) = captures.get(*n) {
                    case.push(output, m.as_bytes());
                }
            }
            ReplacePart::Case(op) => match op {
                // GNU: `\L`/`\U` replace a pending `\u`/`\l` (`\u\L&` is
                // all lower case), while `\L\u&` capitalizes.
                CaseOp::Upper | CaseOp::Lower => {
                    case.mode = Some(*op);
                    case.once = None;
                }
                CaseOp::UpperNext | CaseOp::LowerNext => case.once = Some(*op),
                CaseOp::End => {
                    case.mode = None;
                    case.once = None;
                }
            },
        }
    }
}

/// `y`: map each character through `map`. A byte that isn't valid UTF-8
/// is mapped if the script named it as a raw byte, else passed through.
fn transliterate(text: &[u8], map: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut push = |c: &[u8]| out.extend_from_slice(map.get(c).map_or(c, Vec::as_slice));
    for chunk in text.utf8_chunks() {
        for c in chunk.valid().chars() {
            push(c.encode_utf8(&mut [0u8; 4]).as_bytes());
        }
        for b in chunk.invalid() {
            push(std::slice::from_ref(b));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// List escaping (for `l` command)
// ---------------------------------------------------------------------------

/// Render the pattern space for `l`: `\\` for backslash, `\a \b \f \n \r \t
/// \v` for those controls, a three-digit octal escape for every other
/// byte that isn't printable ASCII (POSIX; GNU treats UTF-8 the same way),
/// printable ASCII as it is. Lines
/// longer than `width - 1` columns are broken with a trailing `\`; a width
/// of 0 means no wrapping (and 1, as in GNU, breaks before every character).
fn list_escape(s: &[u8], width: usize, delimiter: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let mut col = 0usize;
    let mut emit = |out: &mut Vec<u8>, unit: &[u8], cols: usize| {
        if width > 0 && col + cols > width - 1 {
            // The break is a backslash and the record delimiter (GNU).
            out.extend_from_slice(&[b'\\', delimiter]);
            col = 0;
        }
        out.extend_from_slice(unit);
        col += cols;
    };
    // Byte by byte, as GNU sed does in any locale: printable ASCII as is,
    // C escapes by name, and every other byte (UTF-8 included) in octal.
    for &b in s {
        let named: Option<&[u8]> = match b {
            b'\\' => Some(b"\\\\"),
            0x07 => Some(b"\\a"),
            0x08 => Some(b"\\b"),
            0x0C => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0x0B => Some(b"\\v"),
            _ => None,
        };
        if let Some(unit) = named {
            emit(&mut out, unit, 2);
        } else if (0x20..0x7F).contains(&b) {
            emit(&mut out, &[b], 1);
        } else {
            emit(&mut out, format!("\\{b:03o}").as_bytes(), 4);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Compilation: parsed commands → compiled commands
// ---------------------------------------------------------------------------

/// Branch commands before their labels are resolved carry the label name
/// alongside the command.
type Unresolved = (CompiledSedCommand, Option<String>);

struct Compiler {
    extended: bool,
    sandbox: bool,
    /// The result is thrown away: see `Engine::check`.
    check_only: bool,
    /// What is left of `SANDBOX_TOTAL_REGEX_SIZE`.
    sandbox_regex_budget: usize,
    null_data: bool,
    posix: bool,
    commands: Vec<Unresolved>,
    labels: HashMap<String, usize>,
    regexes: Vec<SedRegex>,
    wfiles: Vec<String>,
}

fn resolve_labels(commands: &mut [Unresolved], labels: &HashMap<String, usize>) -> Result<()> {
    for (cmd, label) in commands.iter_mut() {
        let Some(name) = label.take() else { continue };
        let target = *labels
            .get(&name)
            .ok_or_else(|| Error::Fatal(format!("can't find label for jump to `{name}'")))?;
        match &mut cmd.command {
            CompiledCommand::Branch(t)
            | CompiledCommand::BranchIfSub(t)
            | CompiledCommand::BranchIfNotSub(t) => *t = Some(target),
            _ => unreachable!("only branches carry labels"),
        }
    }
    Ok(())
}

impl Compiler {
    fn push(&mut self, address: CompiledAddressRange, command: CompiledCommand) {
        self.commands
            .push((CompiledSedCommand { address, command }, None));
    }

    /// Push a branch whose label is resolved once every label is known.
    fn push_branch(
        &mut self,
        address: AddressRange,
        command: CompiledCommand,
        label: String,
    ) -> Result<()> {
        let address = self.compile_address_range(address)?;
        self.commands
            .push((CompiledSedCommand { address, command }, Some(label)));
        Ok(())
    }

    fn flatten_and_compile(&mut self, commands: Vec<SedCommand>) -> Result<()> {
        for cmd in commands {
            match cmd.command {
                Command::Block(block) => {
                    let addr = self.compile_address_range(cmd.address)?;
                    self.push(addr, CompiledCommand::ScopeStart);
                    self.flatten_and_compile(block)?;
                    self.push(CompiledAddressRange::none(), CompiledCommand::ScopeEnd);
                }
                Command::Label(name) => {
                    // A label defined twice: branches go to the last
                    // definition, as in GNU sed.
                    self.labels.insert(name, self.commands.len());
                    self.push(CompiledAddressRange::none(), CompiledCommand::Noop);
                }
                Command::Branch(Some(label)) => {
                    self.push_branch(cmd.address, CompiledCommand::Branch(None), label)?;
                }
                Command::BranchIfSub(Some(label)) => {
                    self.push_branch(cmd.address, CompiledCommand::BranchIfSub(None), label)?;
                }
                Command::BranchIfNotSub(Some(label)) => {
                    self.push_branch(cmd.address, CompiledCommand::BranchIfNotSub(None), label)?;
                }
                Command::ReadFile(file)
                    if matches!(
                        cmd.address,
                        AddressRange::Single {
                            addr: Address::Line(0),
                            ..
                        }
                    ) =>
                {
                    self.check_sandbox()?;
                    let first = CompiledAddressRange {
                        kind: CompiledAddressKind::Single(CompiledAddress::Line(1)),
                        negated: false,
                    };
                    let path = PathBuf::from(raw::to_os_string(&file));
                    self.push(first, CompiledCommand::InsertFile(path));
                }
                other => {
                    let addr = self.compile_address_range(cmd.address)?;
                    let cc = self.compile_single_command(other)?;
                    self.push(addr, cc);
                }
            }
        }
        Ok(())
    }

    fn compile_regex(
        &mut self,
        pattern: &str,
        case_insensitive: bool,
        multiline: bool,
    ) -> Result<RegexRef> {
        if pattern.is_empty() {
            if case_insensitive || multiline {
                return Err(Error::Parse(
                    "cannot specify modifiers on empty regexp".into(),
                ));
            }
            return Ok(None);
        }
        let syntax = Syntax {
            extended: self.extended,
            multiline,
            null_data: self.null_data,
            posix: self.posix,
            match_nul: false,
        };
        let translated = translate_pattern_full(pattern, syntax).map_err(Error::Parse)?;
        let flags = RegexFlags {
            case_insensitive,
            multiline,
            null_data: self.null_data,
        };
        let re = self.build_regex(flags, &translated.regex)?;
        let for_address = match &translated.for_address {
            Some(regex) => Some(self.build_regex(flags, regex)?),
            None => None,
        };
        self.regexes.push(SedRegex {
            re,
            for_address,
            char_steps: translated.char_steps || case_insensitive,
            flags,
            by_chars: OnceLock::new(),
            groups: translated.groups,
            from_address: false,
        });
        Ok(Some(self.regexes.len() - 1))
    }

    fn build_regex(&mut self, flags: RegexFlags, regex: &str) -> Result<Regex> {
        let mut builder = flags.builder(regex);
        if self.sandbox || self.check_only {
            self.build_within_budget(&mut builder)
        } else {
            Ok(builder.size_limit(REGEX_SIZE_LIMIT).build()?)
        }
    }

    /// Build a regex of a sandboxed (or only checked) script and take its size off the budget.
    /// The regex crate doesn't tell the size, so this finds the smallest of
    /// a few limits that the regex fits in.
    fn build_within_budget(&mut self, builder: &mut RegexBuilder) -> Result<Regex> {
        let most = SANDBOX_REGEX_SIZE_LIMIT.min(self.sandbox_regex_budget);
        let mut limit = most.min(4 << 10);
        loop {
            match builder.size_limit(limit).build() {
                Err(regex::Error::CompiledTooBig(_)) if limit < most => {
                    limit = most.min(limit * 4);
                }
                // Go on checking the rest of the script, without compiling
                // any more of it.
                Err(regex::Error::CompiledTooBig(_)) if self.check_only => {
                    self.sandbox_regex_budget = 0;
                    return Ok(Regex::new("")?);
                }
                Err(regex::Error::CompiledTooBig(_)) => {
                    return Err(Error::Parse(
                        "regular expressions too big for sandbox mode".into(),
                    ));
                }
                built => {
                    self.sandbox_regex_budget -= limit;
                    return Ok(built?);
                }
            }
        }
    }

    fn compile_address_range(&mut self, range: AddressRange) -> Result<CompiledAddressRange> {
        Ok(match range {
            AddressRange::None => CompiledAddressRange::none(),
            AddressRange::Single { addr, negated } => CompiledAddressRange {
                kind: CompiledAddressKind::Single(self.compile_address(addr)?),
                negated,
            },
            AddressRange::Range {
                start,
                end,
                negated,
            } => CompiledAddressRange {
                kind: CompiledAddressKind::Range(
                    self.compile_address(start)?,
                    self.compile_address(end)?,
                ),
                negated,
            },
        })
    }

    fn compile_address(&mut self, addr: Address) -> Result<CompiledAddress> {
        Ok(match addr {
            Address::Line(n) => CompiledAddress::Line(n),
            Address::Last => CompiledAddress::Last,
            Address::Regex {
                pattern,
                case_insensitive,
                multiline,
            } => {
                let regex = self.compile_regex(&pattern, case_insensitive, multiline)?;
                if let Some(index) = regex {
                    self.regexes[index].from_address = true;
                }
                CompiledAddress::Regex(regex)
            }
            // `N~0` is line N (the parser already says so).
            Address::Step { first, step: 0 } => CompiledAddress::Line(first),
            Address::Step { first, step } => CompiledAddress::Step { first, step },
            Address::Following(n) => CompiledAddress::Following(n),
            Address::MultipleOf(n) => CompiledAddress::MultipleOf(n),
        })
    }

    fn check_sandbox(&self) -> Result<()> {
        if self.sandbox {
            Err(Error::Parse(
                "e/r/w commands disabled in sandbox mode".into(),
            ))
        } else {
            Ok(())
        }
    }

    fn wfile(&mut self, name: String) -> Result<usize> {
        self.check_sandbox()?;
        if let Some(i) = self.wfiles.iter().position(|w| *w == name) {
            return Ok(i);
        }
        self.wfiles.push(name);
        Ok(self.wfiles.len() - 1)
    }

    fn compile_single_command(&mut self, cmd: Command) -> Result<CompiledCommand> {
        Ok(match cmd {
            Command::Substitute(sub) => {
                if sub.execute {
                    self.check_sandbox()?;
                }
                let pattern =
                    self.compile_regex(&sub.pattern, sub.case_insensitive, sub.multiline)?;
                let replacement = compile_replacement(&sub.replacement)?;
                if let Some(index) = pattern {
                    check_references(&replacement, &self.regexes[index])?;
                }
                let write_file = sub.write_file.map(|w| self.wfile(w)).transpose()?;
                CompiledCommand::Substitute(CompiledSubstitute {
                    pattern,
                    replacement,
                    global: sub.global,
                    print: sub.print,
                    nth: sub.nth,
                    execute: sub.execute,
                    print_before_execute: sub.print_before_execute,
                    write_file,
                })
            }
            Command::Transliterate { from, to } => {
                let mut map = HashMap::new();
                for (f, t) in from.into_iter().zip(to) {
                    map.entry(f).or_insert(t);
                }
                CompiledCommand::Transliterate(map)
            }
            Command::Print => CompiledCommand::Print,
            Command::PrintFirstLine => CompiledCommand::PrintFirstLine,
            Command::PrintLineNumber => CompiledCommand::PrintLineNumber,
            Command::List(n) => CompiledCommand::List(n),
            Command::Delete => CompiledCommand::Delete,
            Command::DeleteFirstLine => CompiledCommand::DeleteFirstLine,
            Command::Next => CompiledCommand::Next,
            Command::NextAppend => CompiledCommand::NextAppend,
            Command::HoldReplace => CompiledCommand::HoldReplace,
            Command::HoldAppend => CompiledCommand::HoldAppend,
            Command::GetReplace => CompiledCommand::GetReplace,
            Command::GetAppend => CompiledCommand::GetAppend,
            Command::Exchange => CompiledCommand::Exchange,
            Command::Append(t) => CompiledCommand::Append(raw::encode(&t)),
            Command::Insert(t) => CompiledCommand::Insert(raw::encode(&t)),
            Command::Change(t) => CompiledCommand::Change(raw::encode(&t)),
            Command::Branch(_) => CompiledCommand::Branch(None),
            Command::BranchIfSub(_) => CompiledCommand::BranchIfSub(None),
            Command::BranchIfNotSub(_) => CompiledCommand::BranchIfNotSub(None),
            Command::ReadFile(f) => {
                self.check_sandbox()?;
                CompiledCommand::ReadFile(PathBuf::from(raw::to_os_string(&f)))
            }
            Command::ReadLine(f) => {
                self.check_sandbox()?;
                CompiledCommand::ReadLine(PathBuf::from(raw::to_os_string(&f)))
            }
            Command::WriteFile(f) => CompiledCommand::WriteFile(self.wfile(f)?),
            Command::WriteFirstLine(f) => CompiledCommand::WriteFirstLine(self.wfile(f)?),
            Command::PrintFileName => CompiledCommand::PrintFileName,
            Command::Execute(c) => {
                self.check_sandbox()?;
                CompiledCommand::Execute(c)
            }
            Command::Quit(c) => CompiledCommand::Quit(c.unwrap_or(0)),
            Command::QuitNoprint(c) => CompiledCommand::QuitNoprint(c.unwrap_or(0)),
            Command::ClearPattern => CompiledCommand::ClearPattern,
            Command::Noop => CompiledCommand::Noop,
            Command::Label(_) | Command::Block(_) => {
                unreachable!("labels and blocks are handled by flatten_and_compile")
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command;

    fn run_sed(script: &str, input: &str) -> String {
        run_sed_opts(script, input, false)
    }

    fn run_sed_bytes(script: &str, input: &[u8]) -> Vec<u8> {
        let engine = Engine::new(command::parse(script).unwrap(), &Options::default()).unwrap();
        let mut output = Vec::new();
        engine
            .process_stream(io::BufReader::new(io::Cursor::new(input)), &mut output)
            .unwrap();
        output
    }

    fn run_sed_opts(script: &str, input: &str, quiet: bool) -> String {
        let parsed = command::parse(script).unwrap();
        let options = Options {
            quiet,
            ..Options::default()
        };
        let engine = Engine::new(parsed, &options).unwrap();
        let reader = io::Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        engine
            .process_stream(io::BufReader::new(reader), &mut output)
            .unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn substitute_basic() {
        assert_eq!(run_sed("s/foo/bar/", "foo\n"), "bar\n");
    }

    #[test]
    fn execute_command_arg() {
        // `e command` sends the command's output to the stream, then the
        // pattern space is auto-printed.
        assert_eq!(run_sed("1e echo INJECTED", "hello\n"), "INJECTED\nhello\n");
    }

    #[test]
    fn execute_pattern_space() {
        // `e` with no argument runs the pattern space and replaces it.
        assert_eq!(run_sed("e", "echo hi\n"), "hi\n");
    }

    #[test]
    fn version_is_noop() {
        // `v VERSION` does nothing and `;` terminates its argument.
        assert_eq!(run_sed("v 4.2; s/foo/bar/", "foo\n"), "bar\n");
    }

    #[test]
    fn read_line_interleaves() {
        // `R` queues one line of the file per cycle.
        use std::io::Write as _;
        let mut extra = tempfile::NamedTempFile::new().unwrap();
        write!(extra, "X\nY\nZ\n").unwrap();
        let script = format!("R {}", extra.path().display());
        assert_eq!(run_sed(&script, "a\nb\nc\n"), "a\nX\nb\nY\nc\nZ\n");
    }

    #[test]
    fn write_first_line_only() {
        // `W` writes only the first line of the pattern space.
        let target = tempfile::NamedTempFile::new().unwrap();
        let path = target.path().to_path_buf();
        let script = format!("N; W {}", path.display());
        run_sed(&script, "one\ntwo\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
    }

    #[test]
    fn print_file_name() {
        // `F` prints the current input file name.
        let parsed = command::parse("F").unwrap();
        let engine = Engine::new(parsed, &Options::default()).unwrap();
        let mut out = Vec::new();
        engine
            .process_named(
                io::BufReader::new(io::Cursor::new(b"x\n".as_ref())),
                &mut out,
                "my.txt",
            )
            .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "my.txt\nx\n");
    }

    #[test]
    fn substitute_global() {
        assert_eq!(run_sed("s/o/0/g", "foo boo\n"), "f00 b00\n");
    }

    #[test]
    fn substitute_first_only() {
        assert_eq!(run_sed("s/o/0/", "foo\n"), "f0o\n");
    }

    #[test]
    fn substitute_nth() {
        assert_eq!(run_sed("s/o/0/2", "foo boo\n"), "fo0 boo\n");
    }

    #[test]
    fn substitute_ampersand() {
        assert_eq!(run_sed("s/foo/[&]/", "foo\n"), "[foo]\n");
    }

    #[test]
    fn substitute_backreference() {
        assert_eq!(run_sed(r"s/\(f\)\(o\+\)/\2\1/", "foo\n"), "oof\n");
    }

    #[test]
    fn delete_command() {
        assert_eq!(run_sed("2d", "a\nb\nc\n"), "a\nc\n");
    }

    #[test]
    fn print_command_quiet() {
        assert_eq!(run_sed_opts("2p", "a\nb\nc\n", true), "b\n");
    }

    #[test]
    fn address_regex() {
        assert_eq!(
            run_sed("/^b/d", "apple\nbanana\ncherry\n"),
            "apple\ncherry\n"
        );
    }

    #[test]
    fn address_range() {
        assert_eq!(run_sed("2,3d", "a\nb\nc\nd\n"), "a\nd\n");
    }

    #[test]
    fn address_negation() {
        assert_eq!(run_sed("2!d", "a\nb\nc\n"), "b\n");
    }

    #[test]
    fn transliterate() {
        assert_eq!(run_sed("y/abc/xyz/", "abc\n"), "xyz\n");
    }

    #[test]
    fn quit_command() {
        assert_eq!(run_sed("2q", "a\nb\nc\n"), "a\nb\n");
    }

    #[test]
    fn hold_and_get() {
        // Store line 1 in hold, append it after line 2
        assert_eq!(
            run_sed("1h;2G", "first\nsecond\n"),
            "first\nsecond\nfirst\n"
        );
    }

    #[test]
    fn exchange() {
        assert_eq!(run_sed("1{h;d};2{x}", "first\nsecond\n"), "first\n");
    }

    #[test]
    fn labels_and_branch() {
        // Simple loop: replace one 'a' at a time with 'b', branch back if substitution made
        assert_eq!(run_sed(":l\ns/a/b/\nt l", "aaa\n"), "bbb\n");
    }

    #[test]
    fn append_text() {
        assert_eq!(
            run_sed("1a after first", "first\nsecond\n"),
            "first\nafter first\nsecond\n"
        );
    }

    #[test]
    fn insert_text() {
        assert_eq!(
            run_sed("2i before second", "first\nsecond\n"),
            "first\nbefore second\nsecond\n"
        );
    }

    #[test]
    fn line_number() {
        assert_eq!(run_sed("=", "a\nb\n"), "1\na\n2\nb\n");
    }

    #[test]
    fn multiple_commands() {
        assert_eq!(run_sed("s/a/x/; s/b/y/", "ab\n"), "xy\n");
    }

    #[test]
    fn last_line_address() {
        assert_eq!(run_sed("$d", "a\nb\nc\n"), "a\nb\n");
    }

    #[test]
    fn clear_pattern() {
        assert_eq!(run_sed("z", "hello\n"), "\n");
    }

    #[test]
    fn custom_delimiter() {
        assert_eq!(run_sed("s|foo|bar|", "foo\n"), "bar\n");
    }

    #[test]
    fn case_insensitive_sub() {
        assert_eq!(run_sed("s/foo/bar/i", "FOO\n"), "bar\n");
    }

    #[test]
    fn block_with_address() {
        assert_eq!(run_sed("/a/ { s/a/x/; s/$/!/ }", "a\nb\n"), "x!\nb\n");
    }

    #[test]
    fn regex_range_address() {
        assert_eq!(run_sed("/start/,/end/d", "a\nstart\nb\nend\nc\n"), "a\nc\n");
    }

    #[test]
    fn empty_input() {
        assert_eq!(run_sed("s/a/b/", ""), "");
    }

    #[test]
    fn passthrough_no_match() {
        assert_eq!(run_sed("s/xyz/abc/", "hello\n"), "hello\n");
    }

    // ---------------------------------------------------------------
    // Comprehensive coverage tests
    // ---------------------------------------------------------------

    // -- n command --

    #[test]
    fn n_single_line() {
        // n on the only line: print it, exit (no double-print)
        assert_eq!(run_sed("n", "a\n"), "a\n");
    }

    #[test]
    fn n_two_lines() {
        // n on line 1: print "a", read "b" into PS, auto-print "b"
        assert_eq!(run_sed("n", "a\nb\n"), "a\nb\n");
    }

    #[test]
    fn n_with_command_after() {
        // n reads next line, then subsequent commands operate on it
        assert_eq!(run_sed("n;s/b/X/", "a\nb\nc\n"), "a\nX\nc\n");
    }

    #[test]
    fn n_quiet_mode() {
        // With -n, n does NOT print before reading next
        assert_eq!(run_sed_opts("n;p", "a\nb\nc\n", true), "b\n");
    }

    // -- N command --

    #[test]
    fn big_n_appends() {
        // N appends next line to pattern space with \n
        assert_eq!(run_sed("N;s/\\n/ /", "a\nb\n"), "a b\n");
    }

    #[test]
    fn big_n_at_end() {
        // N at last line: print and exit
        assert_eq!(run_sed("N", "a\nb\nc\n"), "a\nb\nc\n");
    }

    // -- D command --

    #[test]
    fn big_d_deletes_first_line_of_pattern() {
        // N;P;D is the classic "sliding window" idiom
        assert_eq!(run_sed("N;P;D", "a\nb\nc\n"), "a\nb\nc\n");
    }

    #[test]
    fn big_d_single_line() {
        // D on single-line pattern space acts like d (deletes every line)
        assert_eq!(run_sed("D", "a\nb\n"), "");
    }

    // -- c command --

    #[test]
    fn change_single_address() {
        assert_eq!(run_sed("2c REPLACED", "a\nb\nc\n"), "a\nREPLACED\nc\n");
    }

    #[test]
    fn change_regex_address() {
        assert_eq!(run_sed("/b/c GONE", "a\nb\nc\n"), "a\nGONE\nc\n");
    }

    /// Indentation in inserted text is load-bearing for anything with syntax
    /// built on it, so `a\`/`i\`/`c\` must emit the whitespace rather than eat it.
    /// The one-line `a text` form is the opposite: there the run of spaces
    /// separates and is dropped.
    #[test]
    fn text_commands_preserve_indentation() {
        for (script, input, want) in [
            // After a backslash the whitespace is content.
            (r"1a\    deep", "X\n", "X\n    deep\n"),
            ("1a\\\n    deep", "X\n", "X\n    deep\n"),
            (r"1i\    deep", "X\n", "    deep\nX\n"),
            (r"1c\    deep", "X\n", "    deep\n"),
            (r"1c\    deep", "A\nB\n", "    deep\nB\n"),
            // Whitespace-only text still emits its line.
            ("1a\\ ", "X\n", "X\n \n"),
            // Without a backslash the whole run separates.
            ("1a    deep", "X\n", "X\ndeep\n"),
            ("1i    deep", "X\n", "deep\nX\n"),
        ] {
            assert_eq!(run_sed(script, input), want, "script: {script:?}");
        }
    }

    // -- P command --

    #[test]
    fn big_p_first_line() {
        // P prints up to first \n in pattern space
        assert_eq!(run_sed("N;P", "first\nsecond\n"), "first\nfirst\nsecond\n");
    }

    // -- i (insert) with address --

    #[test]
    fn insert_before_last() {
        assert_eq!(run_sed("$i END", "a\nb\n"), "a\nEND\nb\n");
    }

    // -- a (append) with regex address --

    #[test]
    fn append_after_match() {
        assert_eq!(run_sed("/b/a AFTER", "a\nb\nc\n"), "a\nb\nAFTER\nc\n");
    }

    // -- Hold space operations --

    #[test]
    fn hold_append_and_get() {
        // H appends to hold; G appends hold to pattern
        assert_eq!(
            run_sed("1H;2G", "first\nsecond\n"),
            "first\nsecond\n\nfirst\n"
        );
    }

    #[test]
    fn hold_get_replace() {
        // h copies to hold; g copies from hold to pattern
        assert_eq!(run_sed("1h;2g", "first\nsecond\n"), "first\nfirst\n");
    }

    #[test]
    fn reverse_lines() {
        // Classic sed reverse: 1!G;h;$!d
        assert_eq!(run_sed("1!G;h;$!d", "a\nb\nc\n"), "c\nb\na\n");
    }

    // -- x (exchange) --

    #[test]
    fn exchange_basic() {
        // Hold starts empty, so x on line 1 gives empty, hold gets "a"
        assert_eq!(run_sed("x", "a\nb\n"), "\na\n");
    }

    // -- Address ranges --

    #[test]
    fn range_regex_to_regex() {
        assert_eq!(run_sed("/start/,/end/d", "a\nstart\nb\nend\nc\n"), "a\nc\n");
    }

    #[test]
    fn range_line_to_last() {
        assert_eq!(run_sed("2,$d", "a\nb\nc\nd\n"), "a\n");
    }

    #[test]
    fn range_negated() {
        // Delete everything NOT in range 2,3
        assert_eq!(run_sed("2,3!d", "a\nb\nc\nd\n"), "b\nc\n");
    }

    #[test]
    fn range_start_equals_end_on_same_line() {
        // 2,2d only deletes line 2
        assert_eq!(run_sed("2,2d", "a\nb\nc\n"), "a\nc\n");
    }

    #[test]
    fn range_regex_no_check_on_start_line() {
        // When start and end regexes could match same line,
        // end is NOT checked on start line (POSIX/GNU behavior)
        assert_eq!(
            run_sed_opts("/\\[start\\]/,/\\[/p", "[start]\nfoo\nbar\n[end]\n", true,),
            "[start]\nfoo\nbar\n[end]\n"
        );
    }

    // -- Step address --

    #[test]
    fn step_even_lines() {
        assert_eq!(run_sed("0~2d", "a\nb\nc\nd\ne\n"), "a\nc\ne\n");
    }

    #[test]
    fn step_odd_lines() {
        assert_eq!(run_sed("1~2d", "a\nb\nc\nd\ne\n"), "b\nd\n");
    }

    // -- Substitute flags --

    #[test]
    fn sub_nth_3() {
        assert_eq!(run_sed("s/a/X/3", "aaaaa\n"), "aaXaa\n");
    }

    #[test]
    fn sub_nth_global() {
        // `Ng` replaces the Nth match and all matches after it.
        assert_eq!(run_sed("s/a/X/2g", "aaaaa\n"), "aXXXX\n");
    }

    #[test]
    fn sub_global_and_print() {
        assert_eq!(run_sed_opts("s/a/X/gp", "aaa\nbbb\n", true), "XXX\n");
    }

    #[test]
    fn sub_escaped_delimiter() {
        // Use | as delimiter, pattern contains |
        assert_eq!(run_sed("s/a\\/b/X/", "a/b\n"), "X\n");
    }

    #[test]
    fn sub_newline_in_replacement() {
        assert_eq!(run_sed("s/a/X\\nY/", "a\n"), "X\nY\n");
    }

    #[test]
    fn sub_tab_in_replacement() {
        assert_eq!(run_sed("s/a/X\\tY/", "a\n"), "X\tY\n");
    }

    #[test]
    fn sub_literal_ampersand() {
        // \& should be literal &
        assert_eq!(run_sed("s/foo/\\&/", "foo\n"), "&\n");
    }

    #[test]
    fn sub_literal_backslash() {
        // \\\\ in replacement → literal backslash
        assert_eq!(run_sed("s/a/\\\\/", "a\n"), "\\\n");
    }

    // -- Branching --

    #[test]
    fn branch_unconditional() {
        // b skip jumps forward past the d command, preserving output
        assert_eq!(run_sed("b skip;d;:skip", "hello\n"), "hello\n");
    }

    #[test]
    fn branch_unconditional_no_label() {
        // b (no label) branches to end of script
        assert_eq!(run_sed("b\nd", "hello\n"), "hello\n");
    }

    #[test]
    fn branch_if_sub_no_match() {
        // t should NOT branch if no sub was made
        assert_eq!(run_sed("s/x/y/;t end;s/a/X/;:end", "abc\n"), "Xbc\n");
    }

    #[test]
    fn branch_if_not_sub() {
        // T branches if last sub was NOT successful
        assert_eq!(
            run_sed("s/x/y/;T skip;s/a/SHOULD_NOT/;:skip", "abc\n"),
            "abc\n"
        );
    }

    // -- l command (list) --

    #[test]
    fn list_command() {
        assert_eq!(run_sed("l", "a\tb\n"), "a\\tb$\na\tb\n");
    }

    // -- = command (line number) with address --

    #[test]
    fn line_number_with_address() {
        assert_eq!(run_sed("2=", "a\nb\nc\n"), "a\n2\nb\nc\n");
    }

    // -- z (clear pattern) --

    #[test]
    fn clear_pattern_in_block() {
        assert_eq!(
            run_sed("/hello/{z;s/$/EMPTY/}", "hello\nworld\n"),
            "EMPTY\nworld\n"
        );
    }

    // -- Multiple commands, complex scripts --

    #[test]
    fn strip_html_tags() {
        assert_eq!(run_sed("s/<[^>]*>//g", "<b>bold</b>\n"), "bold\n");
    }

    #[test]
    fn sed_multiline_join() {
        // Join all lines with space using N and s
        assert_eq!(
            run_sed(":a;N;s/\\n/ /;$!b a", "one\ntwo\nthree\n"),
            "one two three\n"
        );
    }

    #[test]
    fn double_space() {
        // Classic double-spacing: G appends empty hold to pattern
        assert_eq!(run_sed("G", "a\nb\n"), "a\n\nb\n\n");
    }

    #[test]
    fn delete_empty_lines() {
        assert_eq!(run_sed("/^$/d", "a\n\nb\n\nc\n"), "a\nb\nc\n");
    }

    #[test]
    fn multiple_expressions() {
        // Simulates -e 'cmd1' -e 'cmd2' by joining with newline
        assert_eq!(run_sed("s/a/x/\ns/b/y/", "ab\n"), "xy\n");
    }

    #[test]
    fn nested_blocks() {
        assert_eq!(run_sed("1{/a/{s/a/X/}}", "abc\ndef\n"), "Xbc\ndef\n");
    }

    // -- Edge cases --

    #[test]
    fn line_with_no_trailing_newline() {
        // GNU: a last line without a newline is written back without one.
        assert_eq!(run_sed("s/a/X/", "abc"), "Xbc");
    }

    #[test]
    fn single_empty_line() {
        assert_eq!(run_sed("s/^$/EMPTY/", "\n"), "EMPTY\n");
    }

    #[test]
    fn substitute_with_empty_replacement() {
        assert_eq!(run_sed("s/foo//", "foobar\n"), "bar\n");
    }

    #[test]
    fn substitute_with_empty_pattern_match() {
        // Regex that matches empty string at beginning
        assert_eq!(run_sed("s/^/PREFIX: /", "hello\n"), "PREFIX: hello\n");
    }

    #[test]
    fn multiple_ranges_interleaved() {
        // Two separate range commands
        let input = "a\nb\nc\nd\ne\nf\n";
        assert_eq!(run_sed("2,3s/./X/;5,6s/./Y/", input), "a\nX\nX\nd\nY\nY\n");
    }

    #[test]
    fn regex_special_chars() {
        assert_eq!(run_sed("s/\\./X/g", "a.b.c\n"), "aXbXc\n");
    }

    #[test]
    fn regex_anchors() {
        assert_eq!(run_sed("s/^/> /", "hello\n"), "> hello\n");
        assert_eq!(run_sed("s/$/ </", "hello\n"), "hello <\n");
    }

    // -- q and Q --

    #[test]
    fn quit_prints_current_line() {
        // q should print the current line before quitting
        assert_eq!(run_sed("2q", "a\nb\nc\n"), "a\nb\n");
    }

    #[test]
    fn quit_no_print() {
        // Q quits without printing pattern space
        assert_eq!(run_sed("2Q", "a\nb\nc\n"), "a\n");
    }

    // -- Complex real-world scripts --

    #[test]
    fn remove_trailing_whitespace() {
        assert_eq!(
            run_sed("s/[ \t]*$//", "hello   \nworld\t\t\n"),
            "hello\nworld\n"
        );
    }

    #[test]
    fn number_lines() {
        // Print line number then line (like nl)
        assert_eq!(run_sed("=;s/^/  /", "a\nb\n"), "1\n  a\n2\n  b\n");
    }

    #[test]
    fn print_only_matches() {
        // -n with /pattern/p
        assert_eq!(
            run_sed_opts("/foo/p", "foo\nbar\nfoo2\n", true),
            "foo\nfoo2\n"
        );
    }

    #[test]
    fn delete_first_and_last() {
        assert_eq!(run_sed("1d;$d", "a\nb\nc\n"), "b\n");
    }

    #[test]
    fn change_every_matching_line() {
        assert_eq!(
            run_sed("/old/c new", "old\nkeep\nold\n"),
            "new\nkeep\nnew\n"
        );
    }

    fn run_sed_ere(script: &str, input: &str) -> String {
        let parsed = command::parse(script).unwrap();
        let options = Options {
            extended_regexp: true,
            ..Options::default()
        };
        let engine = Engine::new(parsed, &options).unwrap();
        let reader = io::Cursor::new(input.as_bytes());
        let mut output = Vec::new();
        engine.process_stream(reader, &mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    // -- BRE mode (default, GNU-compatible) --

    #[test]
    fn bre_group_and_backreference() {
        assert_eq!(run_sed(r"s/\(a\)/[\1]/", "abc\n"), "[a]bc\n");
    }

    #[test]
    fn bre_plus_is_literal() {
        assert_eq!(run_sed(r"s/ab+/X/", "abbb\n"), "abbb\n");
        assert_eq!(run_sed(r"s/ab+/X/", "ab+c\n"), "Xc\n");
    }

    #[test]
    fn bre_escaped_plus_is_repetition() {
        assert_eq!(run_sed(r"s/ab\+/X/", "abbb\n"), "X\n");
    }

    #[test]
    fn bre_question_is_literal() {
        assert_eq!(run_sed(r"s/ab?/X/", "ab?c\n"), "Xc\n");
        assert_eq!(run_sed(r"s/ab\?c/X/", "ac\n"), "X\n");
    }

    #[test]
    fn bre_alternation_needs_backslash() {
        assert_eq!(run_sed(r"s/a\|b/X/g", "ab\n"), "XX\n");
        assert_eq!(run_sed(r"s/a|b/X/", "a|b\n"), "X\n");
    }

    #[test]
    fn bre_interval_needs_backslash() {
        assert_eq!(run_sed(r"s/ab\{2\}/X/", "abb\n"), "X\n");
        assert_eq!(run_sed(r"s/a{2}/X/", "a{2}\n"), "X\n");
    }

    #[test]
    fn bre_parens_are_literal() {
        assert_eq!(run_sed(r"s/(a)/X/", "(a)\n"), "X\n");
    }

    #[test]
    fn bre_caret_literal_midpattern() {
        assert_eq!(run_sed(r"s/a^b/X/", "a^b\n"), "X\n");
    }

    #[test]
    fn bre_dollar_literal_midpattern() {
        assert_eq!(run_sed(r"s/a$b/X/", "a$b\n"), "X\n");
    }

    #[test]
    fn bracket_class_with_backslash() {
        // GNU: `[\]` matches a literal backslash
        assert_eq!(run_sed(r"s/[\]/X/", "a\\b\n"), "aXb\n");
    }

    // -- delimiter scanning: bracket expressions (GNU/POSIX) --

    #[test]
    fn class_containing_the_delimiter() {
        // GNU: a raw delimiter inside [...] is a member, not the pattern's end.
        assert_eq!(run_sed("s|a[/]b|X|g", "a/b c\n"), "X c\n");
        assert_eq!(run_sed("s/[^/ ]*/X/g", "foo bar\n"), "X X\n");
        assert_eq!(
            run_sed(
                "s/, impl doc [§0-9][0-9A-Za-z./§-]*//g",
                "code, impl doc §9abc rest\n"
            ),
            "code rest\n"
        );
    }

    #[test]
    fn address_class_containing_the_delimiter() {
        assert_eq!(
            run_sed("/[a/]/d", "keep\na/b here\nkeep2\n"),
            "keep\nkeep2\n"
        );
    }

    #[test]
    fn posix_class_terminator_before_the_delimiter() {
        assert_eq!(run_sed("s/[[:digit:]/]/Q/g", "a5/bc\n"), "aQQbc\n");
    }

    #[test]
    fn closing_bracket_first_is_a_class_member() {
        assert_eq!(run_sed("s/[]x]//g", "a]b x]y\n"), "ab y\n");
    }

    #[test]
    fn bre_address_pattern() {
        assert_eq!(run_sed(r"/ab\+/d", "abbb\nxyz\n"), "xyz\n");
        assert_eq!(run_sed(r"/\(ab\)c/d", "abc\nxyz\n"), "xyz\n");
    }

    // -- ERE mode (-E) --

    #[test]
    fn ere_group_and_plus() {
        assert_eq!(run_sed_ere("s/(f)(o+)/\\2\\1/", "foo\n"), "oof\n");
    }

    #[test]
    fn ere_alternation() {
        assert_eq!(run_sed_ere("s/a|b/X/g", "ab\n"), "XX\n");
    }

    // -- \xHH, \oNNN, \dNNN escapes (GNU) --

    #[test]
    fn replacement_hex_escape() {
        assert_eq!(run_sed("N; s/\\n/\\x02/g", "a\nb\n"), "a\x02b\n");
    }

    #[test]
    fn replacement_octal_escape() {
        assert_eq!(run_sed("N; s/\\n/\\o002/g", "a\nb\n"), "a\x02b\n");
    }

    #[test]
    fn replacement_decimal_escape() {
        assert_eq!(run_sed("N; s/\\n/\\d002/g", "a\nb\n"), "a\x02b\n");
    }

    #[test]
    fn replacement_hex_ampersand_is_literal() {
        // \x26 is '&' but must not expand to the whole match
        assert_eq!(run_sed(r"s/ab/\x26/", "ab\n"), "&\n");
    }

    #[test]
    fn pattern_hex_escape() {
        assert_eq!(run_sed(r"s/\x41/Z/", "A\n"), "Z\n");
    }

    #[test]
    fn pattern_octal_escape() {
        assert_eq!(run_sed(r"s/\o101/Z/", "A\n"), "Z\n");
    }

    #[test]
    fn pattern_decimal_escape() {
        assert_eq!(run_sed(r"s/\d065/Z/", "A\n"), "Z\n");
    }
    // =======================================================================
    // POSIX / GNU conformance (checked against GNU sed 4.9)
    // =======================================================================

    fn engine_with(script: &str, options: Options) -> Result<Engine> {
        Engine::new(command::parse(script)?, &options)
    }

    fn run_bytes(script: &str, input: &[u8]) -> Vec<u8> {
        let engine = engine_with(script, Options::default()).unwrap();
        let mut output = Vec::new();
        engine.process_stream(input, &mut output).unwrap();
        output
    }

    fn run_with(script: &str, input: &str, options: Options) -> String {
        let engine = engine_with(script, options).unwrap();
        let mut output = Vec::new();
        engine
            .process_stream(input.as_bytes(), &mut output)
            .unwrap();
        String::from_utf8(output).unwrap()
    }

    fn script_err(script: &str) -> Error {
        match engine_with(script, Options::default()) {
            Err(e) => e,
            Ok(_) => panic!("script {script:?} should be rejected"),
        }
    }

    /// Run over files as the CLI does, returning (output, exit status).
    fn run_files(script: &str, files: &[&Path], options: Options) -> (String, i32) {
        let engine = engine_with(script, options).unwrap();
        let files: Vec<PathBuf> = files.iter().map(|p| p.to_path_buf()).collect();
        let mut out = Vec::new();
        let code = engine.run_to(&files, &mut out).unwrap();
        (String::from_utf8(out).unwrap(), code)
    }

    fn temp_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    // -- regex semantics --

    #[test]
    fn anchors_match_only_at_pattern_space_ends() {
        assert_eq!(run_sed("N;s/^/X/g", "a\nb\n"), "Xa\nb\n");
        assert_eq!(run_sed("N;s/$/X/g", "a\nb\n"), "a\nbX\n");
        assert_eq!(run_sed("s/^a/X/g", "aaa\n"), "Xaa\n");
    }

    #[test]
    fn m_flag_anchors_at_embedded_newlines() {
        assert_eq!(run_sed("N;s/^b/X/M", "a\nb\n"), "a\nX\n");
        assert_eq!(run_sed("N;s/a$/X/M", "a\nb\n"), "X\nb\n");
        assert_eq!(run_sed_opts("N;/^b/Mp", "a\nb\n", true), "a\nb\n");
    }

    #[test]
    fn dot_matches_embedded_newline() {
        assert_eq!(run_sed("N;s/a.b/X/", "a\nb\n"), "X\n");
    }

    #[test]
    fn empty_regex_reuses_the_last_one() {
        assert_eq!(run_sed("/o/s//X/g", "foo\n"), "fXX\n");
        assert_eq!(run_sed("s/o/X/;s//Y/", "foo\n"), "fXY\n");
        assert_eq!(run_sed_opts("/foo/Is//x/p", "FOO\n", true), "x\n");
        let engine = engine_with("s//x/", Options::default()).unwrap();
        let err = engine
            .process_stream(&b"a\n"[..], &mut Vec::new())
            .unwrap_err();
        assert!(err.to_string().contains("no previous regular expression"));
    }

    #[test]
    fn escaped_delimiter_is_the_bare_character() {
        // `\|` with `|` as delimiter is a plain `|`: literal in BRE.
        assert_eq!(run_sed(r"s|a\|b|X|", "a|b\n"), "X\n");
        // `\.` with `.` as delimiter is a plain `.`: any character.
        assert_eq!(run_sed(r"s.a\.b.X.", "axb\n"), "X\n");
        assert_eq!(run_sed(r"s*a\*b*X*", "aab\n"), "X\n");
    }

    #[test]
    fn bracket_expressions_follow_posix() {
        assert_eq!(run_sed("s/[[]/X/", "a[b\n"), "aXb\n");
        // Backslash is literal in a class...
        assert_eq!(run_sed(r"s/[\d]/X/g", "d5\n"), "X5\n");
        assert_eq!(run_sed(r"s/[\b]/X/g", "ab\\\n"), "aXX\n");
        assert_eq!(run_sed(r"s/[a\-z]/X/g", "a-b\n"), "X-X\n");
        // ...except for GNU's character escapes.
        assert_eq!(run_sed(r"N;s/[\n]/X/", "a\nb\n"), "aXb\n");
        assert_eq!(run_sed(r"s/[\t]/X/", "a\tb\n"), "aXb\n");
        assert_eq!(run_sed(r"s/[\x41]/X/", "A\n"), "X\n");
        // Collating symbols and equivalence classes of one character.
        assert_eq!(run_sed("s/[[.a.]]/X/", "ab\n"), "Xb\n");
        assert_eq!(run_sed("s/[[=a=]]/X/", "ab\n"), "Xb\n");
        // Characters the regex crate treats as class operators.
        assert_eq!(run_sed("s/[a&&b]/X/g", "a&b\n"), "XXX\n");
        assert_eq!(run_sed("s/[~]/X/", "~\n"), "X\n");
    }

    #[test]
    fn gnu_regex_escapes() {
        assert_eq!(run_sed(r"s/\`f/X/", "foo\n"), "Xoo\n");
        assert_eq!(run_sed(r"s/o\'/X/", "foo\n"), "foX\n");
        assert_eq!(run_sed(r"s/\<b/X/", "foo bar\n"), "foo Xar\n");
        assert_eq!(run_sed(r"s/o\>/X/", "foo bar\n"), "foX bar\n");
        assert_eq!(run_sed(r"s/\cA/X/", "a\x01b\n"), "aXb\n");
        // An escaped ordinary character is that character.
        assert_eq!(run_sed(r"s/\q/X/", "q\n"), "X\n");
    }

    #[test]
    fn bre_operators_with_nothing_to_repeat_are_literal() {
        assert_eq!(run_sed(r"s/\+a/X/", "+a\n"), "X\n");
        assert_eq!(run_sed(r"s/^*a/X/", "*a\n"), "X\n");
    }

    #[test]
    fn empty_match_right_after_a_match_is_skipped() {
        assert_eq!(run_sed("s/a*/x/g", "baaac\n"), "xbxcx\n");
        assert_eq!(run_sed("s/x*/-/g", "abc\n"), "-a-b-c-\n");
    }

    #[test]
    fn regex_address_flags() {
        assert_eq!(run_sed_opts("/foo/Ip", "FOO\nbar\n", true), "FOO\n");
    }

    // -- replacement --

    #[test]
    fn replacement_escapes() {
        assert_eq!(run_sed("s/a/x\\\ny/", "ab\n"), "x\nyb\n");
        assert_eq!(run_sed(r"s/a/\q/", "ab\n"), "qb\n");
        assert_eq!(run_sed(r"s/a/\cA/", "a\n"), "\x01\n");
        assert_eq!(run_sed(r"s/a/\0\0/", "a\n"), "aa\n");
    }

    #[test]
    fn replacement_case_conversion() {
        assert_eq!(
            run_sed(r"s/\(hello\) \(world\)/\U\1\E \u\2/", "hello world\n"),
            "HELLO World\n"
        );
        assert_eq!(run_sed(r"s/.*/\L&/", "MiXeD\n"), "mixed\n");
        // GNU sed 4.9: `\L` cancels the pending `\u`.
        assert_eq!(run_sed(r"s/.*/\u\L&/", "hELLO\n"), "hello\n");
        assert_eq!(run_sed(r"s/\w\+/\l&/", "ABC\n"), "aBC\n");
    }

    #[test]
    fn invalid_group_reference_is_rejected() {
        let err = script_err(r"s/a/\1/");
        assert!(err.to_string().contains("invalid reference \\1"), "{err}");
        assert_eq!(err.exit_code(), 1);
        assert_eq!(run_sed(r"s/\(a\)/\1\1/", "a\n"), "aa\n");
    }

    #[test]
    fn s_flag_e_runs_the_result() {
        assert_eq!(run_sed("s/hi/there/e", "echo hi\n"), "there\n");
    }

    // -- commands --

    #[test]
    fn transliterate_escapes() {
        assert_eq!(run_sed(r"y/\//|/", "a/b\n"), "a|b\n");
        assert_eq!(run_sed(r"y/abc/\n\t\\/", "abc\n"), "\n\t\\\n");
        assert_eq!(run_sed(r"y/a\q/xy/", "abq\n"), "xby\n");
    }

    #[test]
    fn change_on_a_range_prints_once_at_its_end() {
        assert_eq!(run_sed("2,4c\\\nX", "1\n2\n3\n4\n5\n"), "1\nX\n5\n");
        assert_eq!(run_sed("/2/,/4/c X", "1\n2\n3\n4\n5\n"), "1\nX\n5\n");
        // A range still open at the end of input never prints the text.
        assert_eq!(run_sed("2,10c\\\nX", "1\n2\n3\n"), "1\n");
        // Negated: every selected line is changed.
        assert_eq!(run_sed("2!c\\\nX", "1\n2\n3\n"), "X\n2\nX\n");
        // Inside a block, `c` has no range of its own.
        assert_eq!(run_sed("2,3{c X\n}", "1\n2\n3\n4\n"), "1\nX\nX\n4\n");
    }

    #[test]
    fn zero_address_range() {
        assert_eq!(run_sed("0,/1/d", "1\n2\n3\n"), "2\n3\n");
        assert_eq!(run_sed_opts("0,/1/p", "1\n2\n1\n", true), "1\n");
        assert_eq!(run_sed_opts("1,/1/p", "1\n2\n1\n", true), "1\n2\n1\n");
    }

    #[test]
    fn plus_and_multiple_range_ends() {
        assert_eq!(run_sed("1,+1d", "1\n2\n3\n4\n"), "3\n4\n");
        assert_eq!(
            run_sed_opts("/2/,+2p", "1\n2\n3\n4\n5\n6\n", true),
            "2\n3\n4\n"
        );
        assert_eq!(run_sed("2,~4d", "1\n2\n3\n4\n5\n"), "1\n5\n");
        let ten = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        assert_eq!(run_sed_opts("4,~4p", ten, true), "4\n5\n6\n7\n8\n");
        assert_eq!(run_sed_opts("4,~1p", ten, true), "4\n5\n");
        assert_eq!(run_sed_opts("4,~0p", ten, true), "4\n");
        assert_eq!(run_sed_opts("4,+0p", ten, true), "4\n");
    }

    #[test]
    fn step_address_zero_first() {
        assert_eq!(run_sed_opts("0~2p", "1\n2\n3\n4\n5\n", true), "2\n4\n");
        assert_eq!(run_sed_opts("2~0p", "1\n2\n3\n", true), "2\n");
    }

    #[test]
    fn big_d_keeps_the_append_queue() {
        assert_eq!(
            run_sed("$!N;a foo\nP;D", "1\n2\n3\n"),
            "1\nfoo\n2\n3\nfoo\nfoo\n"
        );
    }

    #[test]
    fn big_n_flushes_appends_and_prints_at_eof() {
        assert_eq!(run_sed("a foo\nN", "1\n2\n3\n"), "foo\n1\n2\n3\nfoo\n");
        let posix = Options {
            posix: true,
            ..Options::default()
        };
        assert_eq!(run_with("N", "1\n2\n3\n", posix), "1\n2\n");
    }

    #[test]
    fn big_t_resets_the_flag_when_it_does_not_branch() {
        assert_eq!(run_sed("s/1/X/;T;s/X/Y/;T;s/Y/Z/", "1\n2\n"), "Z\n2\n");
        assert_eq!(
            run_sed("s/1/X/;T e;s/q/r/;t e;s/$/-no/;:e", "1\n"),
            "X-no\n"
        );
    }

    #[test]
    fn text_escapes() {
        assert_eq!(
            run_sed(r"a hello\tworld\\x\qz", "x\n"),
            "x\nhello\tworld\\xqz\n"
        );
        assert_eq!(run_sed("i\\\nmulti\\\nline", "x\n"), "multi\nline\nx\n");
    }

    #[test]
    fn append_adds_a_missing_final_newline() {
        assert_eq!(run_sed("$a\\", "a"), "a\n");
        assert_eq!(run_sed("a foo", "a"), "a\nfoo\n");
        assert_eq!(run_sed("i foo", "a"), "foo\na");
        assert_eq!(run_sed("=", "a"), "1\na");
    }

    // -- input and output bytes --

    #[test]
    fn missing_final_newline_is_preserved() {
        assert_eq!(run_sed("p", "a"), "a\na");
        assert_eq!(run_sed("$!d", "a\nb"), "b");
        assert_eq!(run_sed("N;P;D", "a\nb"), "a\nb");
    }

    #[test]
    fn missing_newline_travels_with_the_hold_space() {
        // GNU sed 4.9: the mark moves through h/H/g/G/x like the text.
        for (script, want) in [
            ("G", "a\n\nb\n\n"),
            ("g", "\n\n"),
            ("x", "\na\n"),
            ("x;x", "a\nb"),
            ("h;x", "a\nb"),
            ("H;x", "\na\na\nb"),
            ("1h;$g", "a\na\n"),
            ("x;G", "\na\na\nb"),
            ("z;G", "\n\n\n\n"),
        ] {
            assert_eq!(run_sed(script, "a\nb"), want, "script: {script:?}");
        }
    }

    #[test]
    fn bare_negation_selects_no_line() {
        assert_eq!(run_sed_opts("! p", "x\n", true), "");
        assert_eq!(run_sed("! z", "x\n"), "x\n");
    }

    #[test]
    fn interval_with_nothing_to_repeat_is_rejected() {
        for script in [r"s/\{1,2\}/X/", r"s/^\{1,2\}/X/"] {
            let msg = script_err(script).to_string();
            assert!(
                msg.contains("Invalid preceding regular expression"),
                "{msg}"
            );
        }
        // A `\c` ending a replacement is a backslash (GNU).
        assert_eq!(run_sed(r"s/x/a\c/", "x\n"), "a\\\n");
        assert_eq!(run_sed(r"s/a\{1,2\}/X/", "aab\n"), "Xb\n");
    }

    #[test]
    fn multiline_mode_keeps_dot_and_negated_classes_on_one_line() {
        // GNU sed 4.9
        assert_eq!(run_sed("N;s/.*/X/Mg", "a\nb\n"), "X\nX\n");
        assert_eq!(run_sed("N;s/a[^x]b/X/M", "a\nb\n"), "a\nb\n");
        assert_eq!(run_sed_opts("N;/a.b/Mp", "a\nb\n", true), "");
        assert_eq!(run_sed_opts("N;/a.b/p", "a\nb\n", true), "a\nb\n");
    }

    #[test]
    fn zero_start_range_is_open_from_the_start() {
        // GNU sed 4.9: line 1 taken by `N`, or the command not run on it.
        assert_eq!(run_sed("$!N;0,/b/d", "a\nb\nc\n"), "c\n");
        assert_eq!(run_sed("2,${0,/c/d}", "a\nb\nc\n"), "a\n");
        assert_eq!(run_sed("0,/a/d", "a\nb\nc\n"), "b\nc\n");
        assert_eq!(run_sed("0,/b/s/^/X/", "a\nb\nb\n"), "Xa\nXb\nb\n");
    }

    #[test]
    fn ranges_over_lines_skipped_by_n_match_gnu() {
        let seq = |n: usize| (1..=n).map(|i| format!("{i}\n")).collect::<String>();
        let left = |script: &str, n: usize| run_sed(script, &seq(n)).replace('\n', " ");
        // GNU sed 4.9 (seq 12 unless noted).
        assert_eq!(left("N;2,+1d", 7), "5 6 7 ");
        assert_eq!(left("N;N;2,+2d", 9), "7 8 9 ");
        assert_eq!(left("N;N;2,3d", 12), "4 5 6 7 8 9 10 11 12 ");
        assert_eq!(left("N;N;2,5d", 12), "4 5 6 7 8 9 10 11 12 ");
        assert_eq!(left("N;N;4,5d", 12), "1 2 3 4 5 6 7 8 9 10 11 12 ");
        assert_eq!(left("N;N;5,6d", 12), "1 2 3 7 8 9 10 11 12 ");
        assert_eq!(left("N;N;2,/7/d", 12), "10 11 12 ");
        assert_eq!(left("N;N;2,~2d", 12), "7 8 9 10 11 12 ");
        assert_eq!(left("N;N;5,+1d", 12), "1 2 3 10 11 12 ");
        assert_eq!(left("N;N;1,2d", 12), "1 2 3 4 5 6 7 8 9 10 11 12 ");
        assert_eq!(left("$!N;3,4d", 12), "1 2 5 6 7 8 9 10 11 12 ");
        assert_eq!(left("N;N;2p", 6), "1 2 3 4 5 6 ");
        // Unchanged: an exact start, and an end before the start.
        assert_eq!(run_sed_opts("5,3p", &seq(7), true), "5\n");
        assert_eq!(run_sed_opts("2,3p", &seq(7), true), "2\n3\n");
    }

    #[test]
    fn multiple_of_range_end_skipped_by_n_still_ends_it() {
        let seq = (1..=12).map(|i| format!("{i}\n")).collect::<String>();
        let left = |script: &str| run_sed_opts(script, &seq, true).replace('\n', " ");
        // GNU sed 4.9.
        assert_eq!(left("/1/,~2p;n"), "1 3 11 ");
        assert_eq!(left("1,~4p;n"), "1 3 5 ");
        assert_eq!(left("2,~4p;n"), "3 5 ");
        assert_eq!(left("4,~4p;n"), "5 7 9 ");
        assert_eq!(left("3,~2p;N;N"), "4 7 ");
        assert_eq!(left("0~3,~2p;n"), "3 5 9 11 ");
        assert_eq!(left("/1/,~4{N;p}"), "1 2 3 4 5 6 10 11 ");
        assert_eq!(left("4,~4p"), "4 5 6 7 8 ");
    }

    #[test]
    fn char_escapes_in_patterns_keep_their_regex_meaning() {
        // GNU sed 4.9 decodes them before reading the regex.
        assert_eq!(run_sed(r"s/a\x2a/X/", "aaa\n"), "X\n");
        assert_eq!(run_sed(r"s/a\o056/X/", "ab\n"), "X\n");
        assert_eq!(run_sed(r"s/\d094/X/", "a^c\n"), "Xa^c\n");
        assert_eq!(run_sed(r"s/[a\x2dc]/X/g", "abc-\n"), "XXX-\n");
        assert_eq!(run_sed(r"s/[\x5cn]/X/g", "a\\n\n"), "aXX\n");
        assert_eq!(run_sed(r"s/\xc3\xa9*/X/", "ééa\n"), "Xa\n");
        for script in [r"s/a\x5b/X/", r"s/a\x5c/X/", r"s/[\x5e]/X/"] {
            script_err(script);
        }
        assert_eq!(run_sed(r"s/\x5cn/X/", "n\n"), "X\n");
        assert_eq!(run_sed(r"a x\c\", "q\n"), "q\nx\\c\n");
        assert_eq!(run_sed("y/x/\\c\\\n/", "x\n"), "J\n");
        script_err(r"/\c\n/d");
        script_err("a x\\c\\\n");
        // `\c\` takes only another backslash, wherever escapes are decoded.
        for script in [r"/\c\d/d", r"s/x/\c\d/", r"y/x/\c\d/", r"a x\c\d"] {
            let msg = script_err(script).to_string();
            assert!(msg.contains("recursive escaping"), "{script}: {msg}");
        }
    }

    #[test]
    fn posix_classes_cover_unicode() {
        // GNU sed 4.9 in a UTF-8 locale.
        let input = "xaé ß Ж 中 1 ٣ ¡€\u{a0}\u{3000}\n";
        for (class, expected) in [
            ("alpha", "XXX X X X 1 X ¡€\u{a0}\u{3000}\n"),
            ("alnum", "XXX X X X X X ¡€\u{a0}\u{3000}\n"),
            ("digit", "xaé ß Ж 中 X ٣ ¡€\u{a0}\u{3000}\n"),
            ("upper", "xaé ß X 中 1 ٣ ¡€\u{a0}\u{3000}\n"),
            ("lower", "XXX X Ж 中 1 ٣ ¡€\u{a0}\u{3000}\n"),
            ("punct", "xaé ß Ж 中 1 ٣ XXX\u{3000}\n"),
            ("space", "xaéXßXЖX中X1X٣X¡€\u{a0}X\n"),
        ] {
            assert_eq!(run_sed(&format!("s/[[:{class}:]]/X/g"), input), expected);
        }
        assert_eq!(run_sed("s/[^[:alpha:]é]/-/g", "aé1\n"), "aé-\n");
    }

    #[test]
    fn step_address_as_range_end() {
        // GNU sed 4.9: unlike a regex, it is checked on the first line too.
        let input = "1\n2\n3\n4\n5\n6\n";
        assert_eq!(run_sed_opts("2,0~2p", input, true), "2\n");
        assert_eq!(run_sed_opts("3,0~4p", input, true), "3\n4\n");
        assert_eq!(run_sed_opts("1,5~3p", input, true), "1\n2\n3\n4\n5\n");
        assert_eq!(run_sed_opts("/5/,2~0p", input, true), "5\n");
        assert_eq!(run_sed_opts("/2/,4~0p", input, true), "2\n3\n4\n");
    }

    #[test]
    fn r_of_missing_file_or_directory() {
        // GNU sed 4.9.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none");
        assert_eq!(run_sed(&format!("r {}", missing.display()), "a"), "a\n");
        for cmd in ["r", "R"] {
            let script = format!("{cmd} {}", dir.path().display());
            let err = crate::eval(&script, "a\n").unwrap_err().to_string();
            assert!(err.contains("read error on"), "{err}");
        }
    }

    #[test]
    fn w_dev_stdout_tracks_its_own_missing_newline() {
        // GNU sed 4.9.
        assert_eq!(run_sed("w /dev/stdout", "a\nb"), "a\na\nbb");
        assert_eq!(run_sed("w /dev/stdout\np", "a\nb"), "a\na\na\nbb\nb");
    }

    #[test]
    fn t_flag_resets_on_every_read_but_not_on_d() {
        // GNU sed 4.9.
        let run = |s: &str| run_sed(s, "a\nb\nc\n").replace('\n', " ");
        assert_eq!(run("s/a/X/;n;t;s/^/no/"), "X nob c ");
        assert_eq!(run("s/a/X/;N;tx;s/^/no/;:x"), "noX b c ");
        assert_eq!(run("s/a/X/;n;T;s/^/yes/"), "X b c ");
        assert_eq!(run("s/a/X/;$!n;tz;s/$/-/;:z"), "X b- c- ");
        assert_eq!(run("1{N;s/a/X/;P;D};tY;s/^/no/;:Y"), "X b noc ");
    }

    #[test]
    fn escaped_bracket_delimiter_is_an_error_not_a_panic() {
        for script in [r"s[\[[X[", r"s[a\[[X[", r"\[\[[p"] {
            let msg = script_err(script).to_string();
            assert!(msg.contains("Unmatched ["), "{script}: {msg}");
        }
    }

    #[test]
    fn bare_e_ends_its_output_with_a_delimiter() {
        // GNU sed 4.9, even when the input line had no newline.
        assert_eq!(run_sed("e", "echo z"), "z\n");
        assert_eq!(run_sed("N;e", "echo z\necho y"), "z\ny\n");
        // `s///e` keeps the missing newline.
        assert_eq!(run_sed("s/x/echo q/e", "x"), "q");
    }

    #[cfg(unix)]
    #[test]
    fn in_place_keeps_the_setgid_bit_as_root() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, "x\n").unwrap();
        // Only root keeps the bit: for anyone else the kernel (and so GNU
        // sed too) drops it when the new file is written.
        if fs::metadata(&path).unwrap().uid() != 0 {
            return;
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o2755)).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        let engine = Engine::new(command::parse("s/x/y/").unwrap(), &Options::default()).unwrap();
        engine
            .run_in_place(std::slice::from_ref(&path), "")
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "y\n");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            mode
        );
    }

    #[test]
    fn round_eleven_review_fixes() {
        // Bracket escapes (GNU sed 4.9, UTF-8): an escape with no value is
        // just its letter; escaped high bytes join into one character, and
        // bytes that don't form one match nothing.
        assert_eq!(run_sed(r"s/[\x]/X/g", "a\\xb\n"), "a\\Xb\n");
        assert_eq!(run_sed(r"s/[\o]/X/g", "a\\tb\n"), "a\\tb\n");
        assert_eq!(run_sed(r"s/[\xc3]/X/g", "aé\n"), "aé\n");
        assert_eq!(run_sed(r"s/[\xc3\xa9]/X/g", "aé\n"), "aX\n");
        assert_eq!(run_sed(r"s/[\xc3a]/X/g", "aé\n"), "Xé\n");
        assert_eq!(
            run_sed_bytes(r"s/[\xc3]/X/g", b"a\xc3b\n"),
            b"a\xc3b\n".to_vec()
        );
        // An `R` line without a final delimiter is written as read.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f");
        fs::write(&f, "c\nd").unwrap();
        let script = format!("R {}", f.display());
        assert_eq!(run_sed(&script, "a\nb\nc\n"), "a\nc\nb\ndc\n");
    }

    #[test]
    fn round_ten_review_fixes() {
        // Case conversion maps one character to one (GNU sed 4.9).
        assert_eq!(
            run_sed(r"s/.*/\U&/", "aßé\n"),
            "aßÉ\n".replacen('a', "A", 1)
        );
        assert_eq!(run_sed(r"s/.*/\L&/", "AİÉ\n"), "aié\n");
        assert_eq!(run_sed(r"s/.*/\u&/", "ßa\n"), "ßa\n");
        // An escaped `n` delimiter is a literal `n`.
        assert_eq!(run_sed(r"N;sn\nnXng", "a\nb\n"), "a\nb\n");
        assert_eq!(run_sed_opts(r"\n\nnp", "anb\nc\n", true), "anb\n");
        // `pe` prints before running the command; `ep` after.
        assert_eq!(run_sed_opts("s/.*/echo q/pe", "a\n", true), "echo q\n");
        assert_eq!(run_sed_opts("s/.*/echo q/ep", "a\n", true), "q\n");
    }

    #[test]
    fn change_on_a_range_ending_at_last_line() {
        // GNU sed 4.9: the range starts on the last line, so it also ends.
        assert_eq!(run_sed("/x/,$c C", "x\n"), "C\n");
        assert_eq!(run_sed("2,$c C", "a\nx\n"), "a\nC\n");
        assert_eq!(run_sed("1,$c C", "a\nb\n"), "C\n");
        // A range still open at the end prints nothing.
        assert_eq!(run_sed("1,5c C", "a\nb\n"), "");
        assert_eq!(run_sed("2,/b/c C", "a\nb\n"), "a\n");
    }

    #[test]
    fn empty_matches_step_by_character_like_gnu() {
        // glibc steps by character for `I`, word anchors, `\s` and
        // non-simple brackets, and by byte otherwise (GNU sed 4.9).
        assert_eq!(run_sed("s/x*/-/gI", "é\n"), "-é-\n");
        assert_eq!(run_sed("s/[[:space:]]*/-/g", "éa\n"), "-é-a-\n");
        assert_eq!(run_sed("s/x*/-/2I", "é\n"), "é-\n");
        assert_eq!(run_sed("s/[a-c]*/-/g", "é\n"), "-é-\n");
        assert_eq!(run_sed(r"s/x*\b/-/g", "é\n"), "-é-\n");
        assert_eq!(
            run_sed_bytes("s/x*/-/g", "é\n".as_bytes()),
            b"-\xc3-\xa9-\n".to_vec()
        );
        assert_eq!(
            run_sed_bytes(r"s/[a-c]\{0\}x*/-/g", "é\n".as_bytes()),
            b"-\xc3-\xa9-\n".to_vec()
        );
        // An invalid byte is its own character.
        assert_eq!(
            run_sed_bytes("s/x*/-/gI", b"\xff\xc3\xa9\n"),
            b"-\xff-\xc3\xa9-\n".to_vec()
        );
    }

    #[test]
    fn huge_relative_range_end_does_not_overflow() {
        assert_eq!(
            run_sed_opts("1,+18446744073709551615p", "a\nb\n", true),
            "a\nb\n"
        );
        assert_eq!(
            run_sed_opts("1,+99999999999999999999999p", "a\n", true),
            "a\n"
        );
    }

    #[test]
    fn range_ending_at_line_zero_covers_its_start() {
        assert_eq!(run_sed_opts("2,0p", "x\ny\nz\n", true), "y\n");
        assert_eq!(run_sed_opts("/y/,0p", "x\ny\nz\n", true), "y\n");
        assert!(script_err("0,0p").to_string().contains("line address 0"));
    }

    #[test]
    fn hash_n_prefix_means_quiet() {
        for script in ["#n", "#np", "#n p", "#nfoo\np"] {
            assert!(command::script_requests_quiet(script), "{script:?}");
        }
        assert!(!command::script_requests_quiet("#N"));
        assert!(!command::script_requests_quiet(" #n"));
    }

    #[test]
    fn list_wraps_like_gnu() {
        // GNU sed 4.9
        assert_eq!(run_sed_opts("l 1", "abc\n", true), "\\\na\\\nb\\\nc$\n");
        assert_eq!(
            run_sed_opts("l 3", "abcdefgh\n", true),
            "ab\\\ncd\\\nef\\\ngh$\n"
        );
        assert_eq!(
            run_sed_opts("l 6", "ab\u{e9}cd\n", true),
            "ab\\\n\\303\\\n\\251c\\\nd$\n"
        );
    }

    #[test]
    fn numeric_escapes_keep_the_low_byte() {
        // GNU sed 4.9
        assert_eq!(run_bytes(r"s/a/\o777/", b"a\n"), b"\xff\n");
        assert_eq!(run_bytes(r"s/a/\d300/", b"a\n"), b",\n");
        assert_eq!(run_bytes(r"s/\o777/X/", b"\xff\n"), b"X\n");
    }

    #[test]
    fn control_backslash_uses_both_backslashes() {
        assert_eq!(run_bytes(r"s/a/\c\\/", b"a\n"), b"\x1c\n");
        assert_eq!(run_bytes(r"s/\c\\/X/", b"a\x1cb\n"), b"aXb\n");
        assert_eq!(run_bytes(r"s/[\c\\]/X/", b"a\x1cb\n"), b"aXb\n");
    }

    #[test]
    fn intervals_may_omit_the_minimum() {
        assert_eq!(run_sed(r"s/a\{,2\}/X/g", "aab\n"), "XbX\n");
        let ere = || Options {
            extended_regexp: true,
            ..Options::default()
        };
        assert_eq!(run_with("s/a{,2}/X/g", "aab\n", ere()), "XbX\n");
        assert_eq!(run_with("s/a{,}/X/g", "a{,}\n", ere()), "X{X,X}X\n");
    }

    #[test]
    fn bad_bracket_elements_are_rejected() {
        let msg = |s: &str| script_err(s).to_string();
        assert!(msg("s/[[:foo:]]/X/").contains("Invalid character class name"));
        assert!(msg("s/[[.hyphen.]]/X/").contains("Invalid collation character"));
        assert!(msg("s/[[=ab=]]/X/").contains("Invalid collation character"));
        assert_eq!(run_sed("s/[[.-.]]/X/g", "a-b\n"), "aXb\n");
        assert_eq!(run_sed("s/[[:digit:][:alpha:]]/X/g", "a1-\n"), "XX-\n");
    }

    #[test]
    fn null_data_multiline_does_not_anchor_at_newlines() {
        let z = Options {
            null_data: true,
            ..Options::default()
        };
        // GNU sed 4.9
        assert_eq!(run_with("s/^/X/Mg", "a\nb\n", z.clone()), "Xa\nb\n");
        assert_eq!(run_with("s/$/X/Mg", "a\nb\n", z.clone()), "a\nb\nX");
        assert_eq!(run_with("s/a.b/X/M", "a\nb\n", z), "a\nb\n");
    }

    #[test]
    fn null_data_lines_in_the_pattern_space_are_nul_separated() {
        let z = || Options {
            null_data: true,
            ..Options::default()
        };
        let run = |script: &str, input: &str| run_with(script, input, z());
        // GNU sed 4.9: N, G and H join with NUL; P, D and W split at NUL.
        assert_eq!(run("$!N;P", "a\nb\0c\0"), "a\nb\0a\nb\0c\0");
        assert_eq!(run("H;$!d;x", "a\0b\0"), "\0a\0b\0");
        assert_eq!(run("N;P;D", "a\0b\0c\0"), "a\0b\0c\0");
        assert_eq!(run("G;l", "a\0b\0"), "a\\000$\0a\0\0b\\000$\0b\0\0");
        assert_eq!(run("N;l 3", "a\0b\0"), "a\\\0\\000\\\0b$\0a\0b\0");
        assert_eq!(run(r"N;s/a\nb/X/", "a\0b\0"), "a\0b\0");
        assert_eq!(run("N;s/a.b/X/", "a\0b\0"), "X\0");
        // M anchors at NUL; `.` and `[^...]` match neither NUL nor newline.
        assert_eq!(run("N;s/^/>/Mg", "a\nb\0c\0"), ">a\nb\0>c\0");
        assert_eq!(run("N;s/$/</Mg", "a\nb\0c\0"), "a\nb<\0c<\0");
        assert_eq!(run("N;s/a.b/X/M", "a\0b\0"), "a\0b\0");
        assert_eq!(run("N;s/a[^x]b/X/M", "a\0b\0"), "a\0b\0");
        // `e` and `s///e` drop one trailing NUL from the output.
        assert_eq!(run(r#"s/x/printf "a\\0"/e"#, "x\0"), "a\0");
        assert_eq!(run("e", "echo a\0"), "a\n\0");
        // R reads NUL-terminated lines.
        let dir = tempfile::tempdir().unwrap();
        let rf = temp_file(dir.path(), "rf", "R1\0R2\0");
        assert_eq!(
            run(&format!("R {}", rf.display()), "a\0b\0"),
            "a\0R1\0b\0R2\0"
        );
    }

    #[test]
    fn q_terminates_an_unterminated_last_line() {
        // GNU sed 4.9: `q` writes the missing newline, `Q` and `d` don't.
        assert_eq!(run_sed("q", "a"), "a\n");
        assert_eq!(run_sed("$q", "a\nb"), "a\nb\n");
        assert_eq!(run_sed_opts("p;q", "a", true), "a\n");
        assert_eq!(run_sed("p;Q", "a"), "a");
        assert_eq!(run_sed("$!d", "a"), "a");
    }

    #[test]
    fn case_mode_replaces_a_pending_one_shot() {
        // GNU sed 4.9
        assert_eq!(run_sed(r"s/.*/\u\L&/", "ABC\n"), "abc\n");
        assert_eq!(run_sed(r"s/.*/\l\U&/", "abc\n"), "ABC\n");
        assert_eq!(run_sed(r"s/\(b\)\(c\)/\u\L\1\2/", "abc\n"), "abc\n");
        assert_eq!(run_sed(r"s/.*/\L\u&/", "ABC\n"), "Abc\n");
        assert_eq!(run_sed(r"s/.*/\U\l&/", "abc\n"), "aBC\n");
        assert_eq!(run_sed(r"s/b/\u&\u&/", "abc\n"), "aBBc\n");
    }

    #[test]
    fn duplicate_label_branches_to_the_last_definition() {
        // GNU sed 4.9
        assert_eq!(
            run_sed_opts(":a;s/x/y/;ta;p;:a;s/$/2/p", "x\n", true),
            "y2\n"
        );
        assert_eq!(run_sed("b a;:a;p;:a;q", "1\n2\n"), "1\n");
    }

    #[test]
    fn empty_regex_takes_no_modifiers() {
        assert!(
            script_err("s//x/I")
                .to_string()
                .contains("modifiers on empty regexp")
        );
        assert!(
            script_err("//Mp")
                .to_string()
                .contains("modifiers on empty regexp")
        );
    }

    #[test]
    fn text_hex_escape_is_a_byte() {
        assert_eq!(run_bytes(r"a x\xffy", b"1\n"), b"1\nx\xffy\n");
        assert_eq!(run_bytes(r"y/\xff/z/", b"a\xff\n"), b"az\n");
    }

    #[test]
    fn carriage_returns_are_data() {
        assert_eq!(run_sed("p", "a\r\n"), "a\r\na\r\n");
        assert_eq!(run_sed_opts("l", "a\r\n", true), "a\\r$\n");
    }

    #[test]
    fn invalid_utf8_passes_through() {
        assert_eq!(run_bytes("s/a/b/", b"\xff\xfe\na\n"), b"\xff\xfe\nb\n");
        assert_eq!(run_bytes("s/x/y/g", b"x\xffx\n"), b"y\xffy\n");
        // `\xHH` above 0x7F is a byte, in patterns and replacements.
        assert_eq!(run_bytes(r"s/\xff/\xfe/", b"a\xffb\n"), b"a\xfeb\n");
        // ...but in a bracket a lone high byte matches nothing (GNU).
        assert_eq!(run_bytes(r"s/[\xff]/X/", b"a\xffb\n"), b"a\xffb\n");
    }

    #[test]
    fn raw_script_bytes_are_kept() {
        // A Latin-1 script: the 0xE9 byte matches and produces itself.
        let run = |script: &[u8], input: &[u8]| {
            let commands = command::parse_chunks(&raw::decode(script), &[]).unwrap();
            let engine = Engine::new(commands, &Options::default()).unwrap();
            let mut output = Vec::new();
            engine.process_stream(input, &mut output).unwrap();
            output
        };
        assert_eq!(run(b"s/\xe9/\xe8/", b"caf\xe9\n"), b"caf\xe8\n");
        assert_eq!(run(b"y/\xe9/e/", b"caf\xe9\n"), b"cafe\n");
        assert_eq!(run(b"a \xff", b"x\n"), b"x\n\xff\n");
    }

    #[test]
    fn characters_in_the_raw_byte_range_stay_characters() {
        // U+10FFFF stands for byte 0xFF inside the parser (see raw.rs).
        let c = '\u{10FFFF}';
        for (script, expected) in [
            (format!("s/a/{c}/"), format!("{c}{c}\n")),
            (format!("s/{c}/X/"), "aX\n".into()),
            (format!("s/\\{c}/X/"), "aX\n".into()),
            (format!("s/a{c}*/X/"), "X\n".into()),
            (format!("s/[{c}]/X/"), "aX\n".into()),
            (format!("s/[[.{c}.]]/X/"), "aX\n".into()),
            (format!("s/[^{c}]/X/g"), format!("X{c}\n")),
            (r"s/\xf4\x8f\xbf\xbf/X/".into(), "aX\n".into()),
            (format!("y/a{c}/{c}b/"), format!("{c}b\n")),
            (format!("a {c}"), format!("a{c}\n{c}\n")),
        ] {
            assert_eq!(run_sed(&script, &format!("a{c}\n")), expected, "{script}");
        }
    }

    #[test]
    fn y_joins_escaped_utf8_bytes() {
        // GNU sed 4.9.
        assert_eq!(run_sed(r"y/e/\xc3\xa9/", "e\n"), "é\n");
        assert_eq!(run_sed(r"y/\xc3\xa9/e/", "é\n"), "e\n");
        script_err(r"y/\xc3\xa9/ex/");
        script_err(r"y/ab/\xc3\xa9/");
    }

    #[test]
    fn groups_repeated_zero_times_still_count() {
        // GNU sed 4.9; the regex crate drops such groups from its count.
        assert_eq!(run_sed(r"s/\(a\)\{0\}b/[\1]/", "b\n"), "[]\n");
        assert_eq!(run_sed(r"s/\(a\)\{0\}\(b\)/[\1|\2]/", "b\n"), "[|b]\n");
        assert_eq!(run_sed(r"/\(a\)\{0\}b/s//[\1]/", "b\n"), "[]\n");
        script_err(r"s/\(a\)\{0\}b/[\2]/");
    }

    #[test]
    fn text_ends_before_its_escapes_are_decoded() {
        // GNU sed 4.9.
        assert_eq!(run_sed("a\\\\\nx", "a\nb\n"), "\n\na\n\n");
        assert_eq!(run_sed("a\\\\\\\nx", "a\n"), "a\n\\\nx\n");
        assert_eq!(run_sed("a\\\\x", "a\n"), "a\nx\n");
        assert_eq!(run_sed("a x\\c\np", "a\n"), "a\na\nxJ");
    }

    #[cfg(unix)]
    #[test]
    fn e_reads_its_command_like_text() {
        // GNU sed 4.9.
        assert_eq!(run_sed("1e echo a\\\necho b", "x\n"), "a\nb\nx\n");
        assert_eq!(run_sed("1e echo a\\necho b", "x\n"), "a\nb\nx\n");
        assert_eq!(run_sed("1e\\\necho a", "x\n"), "a\nx\n");
        assert_eq!(run_sed("1e echo a }", "x\n"), "a }\nx\n");
    }

    #[test]
    fn backup_names() {
        // GNU sed 4.9: a `*` is the whole path as given.
        for (path, suffix, expected) in [
            ("d/f", ".b", "d/f.b"),
            ("d/f", "bak/*", "bak/d/f"),
            ("d/f", "*.o", "d/f.o"),
            ("f", "bak/*_*", "bak/f_f"),
        ] {
            assert_eq!(
                backup_name(Path::new(path), suffix.as_ref()),
                Path::new(expected),
                "{path} {suffix}"
            );
        }
    }

    #[test]
    fn read_line_files_are_rewound_not_reopened() {
        // GNU sed 4.9: the second file gets the original lines of the first.
        let dir = tempfile::tempdir().unwrap();
        let a = temp_file(dir.path(), "a", "a1\na2\n");
        let c = temp_file(dir.path(), "c", "c1\nc2\n");
        let engine = engine_with(&format!("R {}", a.display()), Options::default()).unwrap();
        engine.run_in_place(&[a.clone(), c.clone()], "").unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1\na1\na2\na2\n");
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "c1\na1\nc2\na2\n");
    }

    #[cfg(unix)]
    #[test]
    fn read_line_files_are_opened_before_the_first_line() {
        // GNU sed 4.9: one that appears later is not seen.
        let dir = tempfile::tempdir().unwrap();
        let late = dir.path().join("late");
        let script = format!("1e echo x > '{0}'\n2R {0}", late.display());
        assert_eq!(run_sed(&script, "a\nb\n"), "a\nb\n");
        assert!(late.exists());
    }

    #[test]
    fn readers_are_not_read_again_after_the_end() {
        // A terminal, where each Ctrl-D ends only one read.
        struct Terminal(Vec<&'static [u8]>);
        impl Read for Terminal {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    panic!("read after the end");
                }
                let chunk = self.0.remove(0);
                buf[..chunk.len()].copy_from_slice(chunk);
                Ok(chunk.len())
            }
        }
        for script in ["p", "$p", "N", "$!N", "n"] {
            for chunks in [vec![&b"x\n"[..], b"y\n", b""], vec![b"x\n", b"y", b""]] {
                let engine =
                    Engine::new(command::parse(script).unwrap(), &Options::default()).unwrap();
                engine
                    .process_stream(io::BufReader::new(Terminal(chunks)), &mut Vec::new())
                    .unwrap();
            }
        }
    }

    #[test]
    fn read_error_part_way_is_not_the_end() {
        // Lines, then an error, as from a failing disk.
        struct Failing(usize);
        impl Read for Failing {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("failed"));
                }
                self.0 -= 1;
                buf[..4].copy_from_slice(b"a\nb\n");
                Ok(4)
            }
        }
        for script in ["p", "$d", "$!N;P;D", ":a;N;$!ba", "n", "$!n"] {
            let engine = engine_with(script, Options::default()).unwrap();
            let result = engine.process_stream(io::BufReader::new(Failing(2)), &mut Vec::new());
            assert!(result.is_err(), "{script}");
        }
    }

    #[test]
    fn decoded_backslash_escapes_the_next_decoded_character() {
        // GNU sed 4.9
        for (pattern, expected) in [
            (r"\x5c\x64", r"5\Y\a"),
            (r"\x5c\x61", r"5\d\Y"),
            (r"\x5c\d", r"5\Y\a"),
            (r"\x5c\x5cd", r"5Y\a"),
            (r"\x5c\\\x61", r"5\dY"),
            (r"\x5c\x5c\x64", r"5Y\a"),
        ] {
            assert_eq!(
                run_sed(&format!("s/{pattern}/Y/"), "5\\d\\a\n"),
                format!("{expected}\n"),
                "{pattern}"
            );
        }
        assert_eq!(run_sed(r"s/\x5c\t/Y/", "a\tb\n"), "aYb\n");
    }

    #[test]
    fn raw_bytes_do_not_split_characters_in_character_steps() {
        // GNU sed 4.9 in a UTF-8 locale. 0xA9 is the second byte of `é`.
        for script in [
            r"s/\xa9/-/I",
            r"s/\xa9 \w/-/",
            r"/\xa9/Id",
            r"s/\xa3[a-c]/-/",
            r"/\xa3[a-c]/d",
        ] {
            assert_eq!(run_sed(script, "é ãc\n"), "é ãc\n", "{script}");
        }
        // Other patterns go a byte at a time, and a stray byte is its own.
        assert_eq!(run_sed_bytes(r"s/\xa9/-/", "é\n".as_bytes()), b"\xc3-\n");
        assert_eq!(
            run_sed_bytes(r"s/\xa9/-/I", b"\xc3\xa9\xa9\n"),
            b"\xc3\xa9-\n"
        );
        assert_eq!(run_sed_bytes(r"s/\xc3/-/I", "é\n".as_bytes()), b"-\xa9\n");
        assert_eq!(run_sed("s/[[=a=]1]\\?/-/g", "é ãc\n"), "-é- -ã-c-\n");
    }

    #[test]
    fn raw_bytes_in_character_steps_take_linear_time() {
        // Minutes if each match inside a character were skipped by itself.
        let text = format!("{}\n", "é".repeat(50_000));
        for script in [
            r"s/\xa9\w*$/Z/I",
            r"s/\xa9\w*/Z/Ig",
            r"/\xa9\s*[[:alpha:]]*$/Id",
        ] {
            assert_eq!(run_sed(script, &text), text, "{script}");
        }
        let text = format!("{}\n", "éb".repeat(20_000));
        assert_eq!(run_sed(r"s/\xa9.*\|b/-/Ig", &text), text.replace('b', "-"));
    }

    #[test]
    fn character_steps_find_matches_after_split_ones() {
        // GNU sed 4.9 in a UTF-8 locale.
        let input = b"\xc3\xa9\xa9 \xc3\xa9b\xa9c\n";
        assert_eq!(
            run_sed_bytes(r"s/\(\xa9\)\(.\)/[\2\1]/Ig", input),
            b"\xc3\xa9[ \xa9]\xc3\xa9b[c\xa9]\n"
        );
        assert_eq!(run_sed_bytes(r"/\xa9c$/I!d", input), input);
    }

    #[test]
    fn multiline_null_data_searches_each_record() {
        // GNU sed 4.9.
        let opts = Options {
            null_data: true,
            ..Options::default()
        };
        for (script, input, expected) in [
            (r"N;s/\S\+/<&>/gM", "a\0b c\0", "<a>\0<b> <c>\0"),
            (r"N;s/\W/X/M", "a\0b\0", "a\0b\0"),
            (r"N;s/\x00/X/M", "a\0b\0", "a\0b\0"),
            (r"N;s/[[:cntrl:]a]\+/X/M", "a\0b\0", "X\0b\0"),
            (r"N;s/\`/X/gM", "a\0b\0", "Xa\0Xb\0"),
            (r"N;s/\'/X/M", "a\0b\0", "aX\0b\0"),
            // An address sees the whole pattern space.
            (r"N;/a\x00b/Md", "a\0b\0", ""),
            (r"N;/a.b/Md", "a\0b\0", ""),
            (r"N;/a.b/Ms//X/", "a\0b\0", "a\0b\0"),
            (r"N;/a\Wb/Md", "a\0b\0", "a\0b\0"),
            // Without `M` a NUL is an ordinary character.
            (r"N;s/\W/X/", "a\0b\0", "aXb\0"),
        ] {
            let engine = Engine::new(command::parse(script).unwrap(), &opts).unwrap();
            let mut out = Vec::new();
            engine.process_stream(input.as_bytes(), &mut out).unwrap();
            assert_eq!(out, expected.as_bytes(), "{script}");
        }
    }

    #[test]
    fn control_escape_at_the_end_of_text() {
        // GNU sed 4.9: the `\c` is dropped, except for `a`.
        assert_eq!(run_sed("i\\foo\\c", "x\n"), "foo\nx\n");
        assert_eq!(run_sed("i\\\nfoo\\c\np", "x\n"), "foo\nx\nx\n");
        assert_eq!(run_sed("c\\foo\\c", "x\ny\n"), "foo\nfoo\n");
        assert_eq!(run_sed("a foo\\c\n", "x\ny\n"), "x\nfooJy\nfooJ");
    }

    #[test]
    fn read_before_the_first_line() {
        // GNU sed 4.9
        let dir = tempfile::tempdir().unwrap();
        let header = temp_file(dir.path(), "header", "H");
        let (f, g) = (
            temp_file(dir.path(), "f", "a\nb\n"),
            temp_file(dir.path(), "g", "c\n"),
        );
        let header = header.display();
        let run = |script: &str| run_sed(script, "a\nb\n");
        assert_eq!(run(&format!("0r{header}")), "Ha\nb\n");
        assert_eq!(run(&format!("1d;0r{header}")), "b\n");
        assert_eq!(run(&format!("0r{header}\nd")), "H");
        let engine = engine_with(&format!("0r{header}"), Options::default()).unwrap();
        engine.run_in_place(&[f.clone(), g.clone()], "").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "Ha\nb\n");
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "Hc\n");
    }

    #[test]
    fn stdin_is_not_a_file_to_write_to() {
        assert_eq!(run_sed("9w /dev/stdin", "a\n"), "a\n");
        let engine = engine_with("w /dev/stdin", Options::default()).unwrap();
        assert!(engine.process_stream(&b"a\n"[..], &mut Vec::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn executed_commands_end_at_a_nul() {
        // GNU sed 4.9
        assert_eq!(run_sed_bytes("s/a/echo a/e", b"a\0b\nc\n"), b"a\nc\n");
        assert_eq!(run_sed_bytes("1e", b"echo k\0b\n"), b"k\n");
    }

    #[test]
    fn last_regex_carries_over_between_files() {
        // GNU sed 4.9: `//` in the second file is the first file's /a/.
        let dir = tempfile::tempdir().unwrap();
        let f = temp_file(dir.path(), "f", "a\nb\n");
        let g = temp_file(dir.path(), "g", "a\n");
        let engine = engine_with("$!{/a/p};//p", Options::default()).unwrap();
        engine.run_in_place(&[f.clone(), g.clone()], "").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "a\na\na\nb\n");
        assert_eq!(std::fs::read_to_string(&g).unwrap(), "a\na\n");
    }

    #[test]
    fn invalid_byte_uses_up_a_one_character_conversion() {
        let mut out = Vec::new();
        let mut case = CaseState {
            mode: Some(CaseOp::Upper),
            once: Some(CaseOp::LowerNext),
        };
        case.push(&mut out, b"\xffab");
        assert_eq!(out, b"\xffAB");
    }

    #[cfg(unix)]
    #[test]
    fn follow_symlinks_names_the_target() {
        // GNU sed 4.9: `F` prints the name the link leads to.
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        temp_file(dir.path(), "real", "x\n");
        std::fs::create_dir(at("d")).unwrap();
        symlink("../real", at("d/link")).unwrap();
        symlink("d/link", at("link2")).unwrap();
        symlink("missing", at("dangling")).unwrap();
        symlink("loop", at("loop")).unwrap();
        let options = Options {
            follow_symlinks: true,
            ..Options::default()
        };
        let engine = engine_with("F", options).unwrap();
        let resolved = at("d/../real");
        let expected = format!("{}\nx\n", resolved.display());
        let mut out = Vec::new();
        assert_eq!(engine.run_to(&[at("link2")], &mut out).unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), expected);
        engine.run_in_place(&[at("link2")], "").unwrap();
        assert_eq!(std::fs::read_to_string(at("real")).unwrap(), expected);
        for name in ["dangling", "loop", "nothing"] {
            assert!(engine.run_to(&[at(name)], Vec::new()).is_err(), "{name}");
            assert!(engine.run_in_place(&[at(name)], "").is_err(), "{name}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn in_place_keeps_access_control_lists() {
        use rustix::fs::{XattrFlags, getxattr, setxattr};
        const ACCESS: &str = "system.posix_acl_access";
        const DEFAULT: &str = "system.posix_acl_default";
        // user::rw-, user:12345:rw-, group::r--, mask::rw-, other::---
        let mut acl = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01u16, 6u16, u32::MAX),
            (0x02, 6, 12345),
            (0x04, 4, u32::MAX),
            (0x10, 6, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            acl.extend(tag.to_le_bytes());
            acl.extend(perm.to_le_bytes());
            acl.extend(id.to_le_bytes());
        }
        let dir = tempfile::tempdir().unwrap();
        let with = temp_file(dir.path(), "with", "1\n");
        let without = temp_file(dir.path(), "without", "1\n");
        if setxattr(&with, ACCESS, &acl, XattrFlags::empty()).is_err() {
            // This file system has no such lists.
            return;
        }
        // New files in the directory, such as the temporary one, get a list.
        setxattr(dir.path(), DEFAULT, &acl, XattrFlags::empty()).unwrap();
        let engine = engine_with("s/1/2/", Options::default()).unwrap();
        engine
            .run_in_place(&[with.clone(), without.clone()], "")
            .unwrap();
        let mut buf = [0u8; 256];
        let len = getxattr(&with, ACCESS, &mut buf[..]).unwrap();
        assert_eq!(buf[..len], acl[..]);
        assert_eq!(group_permissions(&acl), 4);
        assert_eq!(group_permissions(&[]), 0);
        assert!(getxattr(&without, ACCESS, &mut buf[..]).is_err());
        assert_eq!(std::fs::read_to_string(&with).unwrap(), "2\n");
    }

    #[test]
    fn posix_mode_keeps_backslashes_in_brackets() {
        // GNU sed 4.9 --posix.
        let posix = |script: &str, input: &str| {
            let options = Options {
                posix: true,
                ..Options::default()
            };
            run_with(script, input, options)
        };
        assert_eq!(posix(r"s/[\n]/X/g", "a\\nb\n"), "aXXb\n");
        assert_eq!(posix(r"s/[\x41]/X/g", "\\xA41\n"), "XXAXX\n");
        assert_eq!(posix(r"s/[\\n]/X/g", "a\\nb\n"), "aXXb\n");
        assert_eq!(posix(r"s/[\c]/X/g", "\\c\n"), "XX\n");
        assert_eq!(posix(r"s/\t/X/", "a\tb\n"), "aXb\n");
    }

    #[test]
    fn large_intervals_of_classes_compile() {
        for class in ["[[:alnum:]]", "[[:print:]]", "[[:alpha:]]", r"\w"] {
            assert_eq!(
                run_sed(&format!(r"s/{class}\{{1,255\}}/X/"), "abc\n"),
                "X\n"
            );
        }
    }

    #[test]
    fn empty_regex_checks_group_references() {
        // GNU sed 4.9: an error if it reuses a regex of an address for the
        // first time, else the group is empty.
        assert!(crate::eval(r"/x/p;s//\1/", "ab\n").is_err());
        assert_eq!(run_sed(r"s/a/a/;s//[\1]/", "ab\n"), "[]b\n");
        assert_eq!(run_sed(r"/a/s//a/;s//[\1]/", "ab\n"), "[]b\n");
        assert!(crate::eval(r"/a/s//[\1]/", "ab\n").is_err());
        assert!(crate::eval(r"/\(a\)/s//[\2]/", "ab\n").is_err());
        assert_eq!(run_sed(r"/\(a\)/s//[\1]/", "ab\n"), "[a]b\n");
        assert_eq!(run_sed(r"s/z//;s//\1/", "ab\n"), "ab\n");
    }

    #[test]
    fn unbuffered_output_is_flushed_before_the_next_read() {
        // What the writer had received, flushed, at each read.
        use std::cell::RefCell;
        use std::rc::Rc;
        #[derive(Clone, Default)]
        struct Shared(Rc<RefCell<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        struct Lines(Vec<&'static [u8]>, Shared, Rc<RefCell<Vec<usize>>>);
        impl Read for Lines {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.2.borrow_mut().push(self.1.0.borrow().len());
                if self.0.is_empty() {
                    return Ok(0);
                }
                let line = self.0.remove(0);
                buf[..line.len()].copy_from_slice(line);
                Ok(line.len())
            }
        }
        let options = Options {
            unbuffered: true,
            quiet: true,
            ..Options::default()
        };
        let engine = engine_with(":a;p;n;ba", options).unwrap();
        let (shared, seen) = (Shared::default(), Rc::default());
        let input = Lines(vec![b"a\n", b"b\n"], shared.clone(), Rc::clone(&seen));
        let mut out = io::BufWriter::new(shared);
        engine
            .process_stream(io::BufReader::new(input), &mut out)
            .unwrap();
        assert_eq!(seen.borrow()[..3], [0, 2, 4]);
    }

    #[test]
    fn null_data_terminators() {
        let z = || Options {
            null_data: true,
            ..Options::default()
        };
        assert_eq!(run_with("s/^/X/", "a\0b\0", z()), "Xa\0Xb\0");
        assert_eq!(run_with("=", "a\0b", z()), "1\0a\x002\0b");
        // GNU: `i` text ends with the delimiter, `a` text with a newline.
        assert_eq!(run_with("a foo\ni bar\nl", "a\0", z()), "bar\0a$\0a\0foo\n");
    }

    // -- l --

    #[test]
    fn list_uses_octal_and_wraps() {
        assert_eq!(run_sed_opts("l", "\x01\t\x7f\n", true), "\\001\\t\\177$\n");
        assert_eq!(
            run_sed_opts("l", "\x1b\x0b\x08\x0c\x07\\\n", true),
            "\\033\\v\\b\\f\\a\\\\$\n"
        );
        let long = "a".repeat(94);
        assert_eq!(
            run_sed_opts("l", &format!("{long}\n"), true),
            format!("{}\\\n{}$\n", "a".repeat(69), "a".repeat(25))
        );
        assert_eq!(
            run_sed_opts("l 5", "abcdefghij\n", true),
            "abcd\\\nefgh\\\nij$\n"
        );
        assert_eq!(
            run_sed_opts("l 0", &format!("{long}\n"), true),
            format!("{long}$\n")
        );
        let narrow = Options {
            quiet: true,
            line_length: Some(4),
            ..Options::default()
        };
        assert_eq!(
            run_with("l", "abcdefghij\n", narrow),
            "abc\\\ndef\\\nghi\\\nj$\n"
        );
        // An escape is never split across lines.
        assert_eq!(
            run_sed_opts("l", &format!("{}\x01\n", "a".repeat(69)), true),
            format!("{}\\\n\\001$\n", "a".repeat(69))
        );
        // Printable UTF-8 is shown as is; invalid bytes in octal.
        // GNU sed 4.9 prints UTF-8 in octal too, even in a UTF-8 locale.
        assert_eq!(run_sed_opts("l", "é\n", true), "\\303\\251$\n");
        assert_eq!(run_bytes("l;d", b"\xff\n"), b"\\377$\n");
    }

    // -- w and r --

    #[test]
    fn w_files_are_truncated_and_shared() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(dir.path(), "out", "old contents\n");
        let p = path.display();
        run_sed_opts(&format!("s/1/X/w {p}\nw {p}"), "1\n2\n", true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "X\nX\n2\n");
    }

    #[test]
    fn w_filename_runs_to_end_of_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("out;p");
        assert_eq!(run_sed(&format!("w {}", p.display()), "x\n"), "x\n");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "x\n");
    }

    #[test]
    fn w_dev_stdout_interleaves_with_output() {
        assert_eq!(run_sed("w /dev/stdout\ns/^/X/", "1\n2\n"), "1\nX1\n2\nX2\n");
        assert_eq!(run_sed_opts("s/x/y/w /dev/stdout", "x\n", true), "y\n");
    }

    #[test]
    fn w_without_final_newline() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("o");
        run_sed_opts(&format!("w {}", p.display()), "a", true);
        assert_eq!(std::fs::read(&p).unwrap(), b"a");
    }

    #[test]
    fn r_copies_the_file_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let p = temp_file(dir.path(), "nonl", "x");
        assert_eq!(run_sed(&format!("r {}", p.display()), "1\n2\n"), "1\nx2\nx");
        let p = temp_file(dir.path(), "ws", "  spaced  \n\n");
        assert_eq!(
            run_sed(&format!("r {}", p.display()), "1\n"),
            "1\n  spaced  \n\n"
        );
    }

    // -- labels --

    #[test]
    fn undefined_label_is_fatal() {
        let err = script_err("b nolabel");
        assert!(
            err.to_string()
                .contains("can't find label for jump to `nolabel'")
        );
        assert_eq!(err.exit_code(), 4);
    }

    #[test]
    fn branch_label_ends_at_semicolon_or_brace() {
        assert_eq!(run_sed_opts("b a ; :a ;p", "a\n", true), "a\n");
        assert_eq!(run_sed_opts("{b a};:a;p", "a\n", true), "a\n");
    }

    // -- sandbox --

    #[test]
    fn sandbox_limits_the_size_of_regexes() {
        let compile = |script: &str, sandbox| {
            let options = Options {
                sandbox,
                ..Options::default()
            };
            Engine::new(command::parse(script).unwrap(), &options).map(|_| ())
        };
        // One regex that is too big, and many that are too big together.
        let big = r"s/\w\{1,255\}/x/";
        assert!(compile(big, false).is_ok());
        assert!(compile(big, true).is_err());
        let many = vec![r"s/\w\{1,20\}/x/"; 200].join("\n");
        assert!(compile(&many[..many.find('\n').unwrap()], true).is_ok());
        assert!(compile(&many, true).is_err());
        // An ordinary long script is fine.
        let long = vec!["/^foo *=/s/[a-z]*$/bar/g"; 2000].join("\n");
        assert!(compile(&long, true).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn in_place_keeps_the_file_when_w_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, "keep\nsecret\n").unwrap();
        let commands = command::parse("/secret/{w /dev/full\nd}").unwrap();
        let engine = Engine::new(commands, &Options::default()).unwrap();
        assert!(
            engine
                .run_in_place(std::slice::from_ref(&path), ".bak")
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep\nsecret\n");
        assert!(!dir.path().join("f.bak").exists());
    }

    #[test]
    fn sandbox_rejects_e_r_w() {
        for script in ["e ls", "s/a/b/e", "w f", "s/a/b/w f", "r f", "R f", "W f"] {
            let options = Options {
                sandbox: true,
                ..Options::default()
            };
            let err = engine_with(script, options).err().expect(script);
            assert!(err.to_string().contains("sandbox"), "{script}: {err}");
        }
    }

    // -- multiple files --

    #[test]
    fn r_file_starts_over_for_each_separate_file() {
        let dir = tempfile::tempdir().unwrap();
        let rf = temp_file(dir.path(), "rf", "R1\nR2\n");
        let f1 = temp_file(dir.path(), "f1", "1\n");
        let f2 = temp_file(dir.path(), "f2", "2\n");
        let script = format!("R {}", rf.display());
        let separate = Options {
            separate: true,
            ..Options::default()
        };
        assert_eq!(
            run_files(&script, &[&f1, &f2], separate),
            ("1\nR1\n2\nR1\n".into(), 0)
        );
        // One continuous stream keeps reading where it left off.
        assert_eq!(
            run_files(&script, &[&f1, &f2], Options::default()),
            ("1\nR1\n2\nR2\n".into(), 0)
        );
        // -i too.
        let engine = engine_with(&script, Options::default()).unwrap();
        engine.run_in_place(&[f1.clone(), f2.clone()], "").unwrap();
        assert_eq!(fs::read_to_string(&f2).unwrap(), "2\nR1\n");
    }

    #[test]
    fn later_files_are_opened_only_when_needed() {
        // GNU sed 4.9: the next file is looked at only when `$`, `n` or `N`
        // needs to know whether this is the last line.
        let dir = tempfile::tempdir().unwrap();
        let one = temp_file(dir.path(), "one", "a\n");
        let missing = dir.path().join("missing");
        let quiet = || Options {
            quiet: true,
            ..Options::default()
        };
        // `q` never asks, so the missing file is never opened.
        assert_eq!(
            run_files("q", &[&one, &missing], Options::default()),
            ("a\n".into(), 0)
        );
        // `$` asks: the missing file is reported (status 2) and skipped.
        assert_eq!(
            run_files("$p", &[&one, &missing], quiet()),
            ("a\n".into(), 2)
        );
        // A read error while only probing counts as an empty file...
        assert_eq!(
            run_files("$p", &[&one, dir.path()], quiet()),
            ("a\n".into(), 0)
        );
        // ...but reading the next line from it is fatal, after the output so far.
        let engine = engine_with("p", Options::default()).unwrap();
        let mut out = Vec::new();
        let err = engine
            .run_to(&[one.clone(), dir.path().to_path_buf()], &mut out)
            .unwrap_err();
        assert_eq!(out, b"a\na\n");
        assert!(err.to_string().contains("read error on"), "{err}");
        assert_eq!(err.exit_code(), 4);
    }

    #[test]
    fn files_are_one_continuous_stream() {
        let dir = tempfile::tempdir().unwrap();
        let a = temp_file(dir.path(), "a", "a1\na2\n");
        let b = temp_file(dir.path(), "b", "b1\nb2\n");
        let quiet = || Options {
            quiet: true,
            ..Options::default()
        };
        assert_eq!(run_files("$p", &[&a, &b], quiet()), ("b2\n".into(), 0));
        assert_eq!(
            run_files("=", &[&a, &b], quiet()),
            ("1\n2\n3\n4\n".into(), 0)
        );
        assert_eq!(
            run_files("2q", &[&a, &b], Options::default()),
            ("a1\na2\n".into(), 0)
        );
        // `$` still finds the last line when trailing files are empty.
        let empty = temp_file(dir.path(), "e", "");
        assert_eq!(run_files("$p", &[&a, &empty], quiet()), ("a2\n".into(), 0));
    }

    #[test]
    fn separate_files_reset_their_state() {
        let dir = tempfile::tempdir().unwrap();
        let a = temp_file(dir.path(), "a", "1\n2\n");
        let b = temp_file(dir.path(), "b", "3\n4\n");
        let sep = |quiet| Options {
            separate: true,
            quiet,
            ..Options::default()
        };
        assert_eq!(run_files("$=", &[&a, &b], sep(true)), ("2\n2\n".into(), 0));
        assert_eq!(run_files("1d", &[&a, &b], sep(false)), ("2\n4\n".into(), 0));
        assert_eq!(
            run_files("x", &[&a, &b], sep(false)),
            ("\n1\n\n3\n".into(), 0)
        );
        assert_eq!(run_files("/2/,3p", &[&a, &b], sep(true)), ("2\n".into(), 0));
        // `q` stops every file.
        assert_eq!(run_files("1q", &[&a, &b], sep(false)), ("1\n".into(), 0));
    }

    #[test]
    fn unreadable_files_are_reported_and_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let a = temp_file(dir.path(), "a", "a1\n");
        let missing = dir.path().join("missing");
        let quiet = Options {
            quiet: true,
            ..Options::default()
        };
        assert_eq!(run_files("$p", &[&a, &missing], quiet), ("a1\n".into(), 2));
        // GNU sed 4.9: once a file couldn't be read, the status is 2 even
        // if the script then quits with a code...
        assert_eq!(
            run_files("q5", &[&missing, &a], Options::default()),
            ("a1\n".into(), 2)
        );
        // ...but a file never opened (the script quit first) is no error.
        assert_eq!(
            run_files("q5", &[&a, &missing], Options::default()),
            ("a1\n".into(), 5)
        );
    }

    #[test]
    fn a_directory_is_a_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with("p", Options::default()).unwrap();
        let err = engine
            .run_to(&[dir.path().to_path_buf()], Vec::new())
            .unwrap_err();
        assert!(err.to_string().starts_with("read error on"), "{err}");
        assert_eq!(err.exit_code(), 4);
    }

    #[test]
    fn quit_exit_codes_are_returned() {
        let dir = tempfile::tempdir().unwrap();
        let a = temp_file(dir.path(), "a", "1\n2\n");
        assert_eq!(
            run_files("q5", &[&a], Options::default()),
            ("1\n".into(), 5)
        );
        assert_eq!(
            run_files("2Q7", &[&a], Options::default()),
            ("1\n".into(), 7)
        );
    }

    // -- in-place --

    #[test]
    fn in_place_edits_and_backups() {
        let dir = tempfile::tempdir().unwrap();
        let f = temp_file(dir.path(), "f", "z\n");
        let engine = engine_with("s/z/Z/", Options::default()).unwrap();
        assert_eq!(
            engine
                .run_in_place(std::slice::from_ref(&f), ".bak")
                .unwrap(),
            0
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "Z\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.bak")).unwrap(),
            "z\n"
        );

        let engine = engine_with("s/Z/W/", Options::default()).unwrap();
        engine
            .run_in_place(std::slice::from_ref(&f), "*.old")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.old")).unwrap(),
            "Z\n"
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "W\n");
    }

    #[cfg(unix)]
    #[test]
    fn in_place_names_need_not_be_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        fs::write(&f, "x\n").unwrap();
        let engine = Engine::new(command::parse("F").unwrap(), &Options::default()).unwrap();
        engine
            .run_in_place(
                std::slice::from_ref(&f),
                std::ffi::OsStr::from_bytes(b".\xff"),
            )
            .unwrap();
        assert_eq!(
            fs::read(&f).unwrap(),
            [f.as_os_str().as_bytes(), b"\nx\n"].concat()
        );
        let backup = dir
            .path()
            .join(std::ffi::OsStr::from_bytes(b"caf\xe9.\xff"));
        assert_eq!(fs::read(backup).unwrap(), b"x\n");
    }

    #[test]
    fn in_place_quit_keeps_only_the_output_so_far() {
        let dir = tempfile::tempdir().unwrap();
        let f = temp_file(dir.path(), "f", "1\n2\n3\n");
        let engine = engine_with("2q3", Options::default()).unwrap();
        assert_eq!(
            engine.run_in_place(std::slice::from_ref(&f), "").unwrap(),
            3
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "1\n2\n");
    }

    #[test]
    fn in_place_keeps_a_missing_final_newline() {
        let dir = tempfile::tempdir().unwrap();
        let f = temp_file(dir.path(), "f", "x");
        let engine = engine_with("s/x/y/", Options::default()).unwrap();
        engine.run_in_place(std::slice::from_ref(&f), "").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"y");
    }

    #[test]
    fn in_place_rejects_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with("p", Options::default()).unwrap();
        let err = engine
            .run_in_place(&[dir.path().to_path_buf()], "")
            .unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
        assert_eq!(err.exit_code(), 4);
    }

    #[test]
    fn in_place_missing_file_is_status_2() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine_with("p", Options::default()).unwrap();
        assert_eq!(
            engine.run_in_place(&[dir.path().join("nope")], "").unwrap(),
            2
        );
    }

    #[cfg(unix)]
    #[test]
    fn in_place_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = temp_file(dir.path(), "real", "q\n");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // Default (GNU): the link is replaced by the edited file.
        let engine = engine_with("s/q/Q/", Options::default()).unwrap();
        engine
            .run_in_place(std::slice::from_ref(&link), "")
            .unwrap();
        assert!(
            !std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "q\n");
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "Q\n");

        // --follow-symlinks: the target is edited and the link kept.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let follow = Options {
            follow_symlinks: true,
            ..Options::default()
        };
        let engine = engine_with("s/q/R/", follow).unwrap();
        engine
            .run_in_place(std::slice::from_ref(&link), "")
            .unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "R\n");
    }

    #[cfg(unix)]
    #[test]
    fn in_place_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = temp_file(dir.path(), "f", "p\n");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        let engine = engine_with("s/p/P/", Options::default()).unwrap();
        engine.run_in_place(std::slice::from_ref(&f), "").unwrap();
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }
}
