use clap::{CommandFactory, FromArgMatches, Parser};
use std::ffi::OsString;
use std::io::Read;
use std::path::PathBuf;

use crate::command::Script;

/// GNU sed's usage line, printed when no script is given.
pub const USAGE: &str = "Usage: sed [OPTION]... {script-only-if-no-other-script} [input-file]...";

#[derive(Parser, Debug, Default, Clone)]
#[command(
    name = "sed",
    version,
    about = "A GNU-compatible stream editor implemented in Rust",
    long_about = "A GNU-compatible stream editor implemented in Rust.\n\n\
        Patterns are basic regular expressions (BRE) by default, as in GNU \
        sed; pass -E/-r for extended regular expressions (ERE). \
        Backreferences within patterns are not supported.",
    override_usage = "sed [OPTION]... {script-only-if-no-other-script} [input-file]...",
    // Like getopt, accept a flag given twice (`-n -n`, `-E -r`); for
    // options with a value, the last one wins.
    args_override_self = true,
    // GNU getopt accepts any unambiguous prefix of a long option.
    infer_long_args = true,
    max_term_width = 100
)]
pub struct Options {
    /// Suppress automatic printing of pattern space
    #[arg(short = 'n', long = "quiet", visible_alias = "silent")]
    pub quiet: bool,

    /// Add the script to the commands to be executed
    #[arg(
        short = 'e',
        long = "expression",
        value_name = "SCRIPT",
        allow_hyphen_values = true
    )]
    pub expressions: Vec<OsString>,

    /// Add the contents of script-file to the commands to be executed
    /// (`-` reads the script from standard input)
    #[arg(
        short = 'f',
        long = "file",
        value_name = "SCRIPT-FILE",
        allow_hyphen_values = true
    )]
    pub script_files: Vec<PathBuf>,

    /// Edit files in place (makes backup if SUFFIX supplied).
    /// Use --in-place=SUFFIX or -iSUFFIX (no space) for backups; a `*` in
    /// SUFFIX is replaced by the file name.
    #[arg(
        long = "in-place",
        value_name = "SUFFIX",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true
    )]
    pub in_place: Option<OsString>,

    /// Specify the desired line-wrap length for the `l` command (0 means
    /// never wrap)
    #[arg(
        short = 'l',
        long = "line-length",
        value_name = "N",
        allow_hyphen_values = true,
        value_parser = parse_line_length
    )]
    pub line_length: Option<usize>,

    /// Disable GNU behaviour that conflicts with POSIX (`N` on the last
    /// line quits without printing)
    #[arg(long = "posix")]
    pub posix: bool,

    /// Use extended regular expressions instead of basic regular expressions
    #[arg(short = 'E', short_alias = 'r', long = "regexp-extended")]
    pub extended_regexp: bool,

    /// Consider files as separate rather than as a single continuous stream
    #[arg(short = 's', long = "separate")]
    pub separate: bool,

    /// With -i, edit the file a symlink points to instead of replacing the
    /// symlink
    #[arg(long = "follow-symlinks")]
    pub follow_symlinks: bool,

    /// Reject the e, r and w commands (and the e and w flags of s)
    #[arg(long = "sandbox")]
    pub sandbox: bool,

    /// Flush output after every line
    #[arg(short = 'u', long = "unbuffered")]
    pub unbuffered: bool,

    /// Open files in binary mode (no effect: files are always binary here)
    #[arg(short = 'b', long = "binary")]
    pub binary: bool,

    /// Separate lines by NUL characters
    #[arg(short = 'z', long = "null-data", visible_alias = "zero-terminated")]
    pub null_data: bool,

    /// The `-e` and `-f` scripts in command-line order. Filled in by
    /// [`parse_args`]; when empty, [`Options::script_and_files`] takes all
    /// of `expressions` and then all of `script_files`.
    #[arg(skip)]
    pub script_order: Vec<ScriptSource>,

    /// [SCRIPT] [INPUT-FILE...]
    #[arg(value_name = "ARGS")]
    pub args: Vec<OsString>,
}

/// One piece of the script given on the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptSource {
    /// `-e SCRIPT`
    Expression(OsString),
    /// `-f FILE`
    File(PathBuf),
}

/// Parse the command line (including the program name) into [`Options`],
/// applying GNU sed's `-i[SUFFIX]` syntax and recording the order of the
/// `-e`/`-f` scripts. Options may come after operands, as with GNU
/// `getopt`; `--` ends the options.
///
/// `posixly_correct` says whether the `POSIXLY_CORRECT` environment variable
/// is set: the first operand then ends the options too, and `--posix` is on.
pub fn parse_args(
    raw: impl IntoIterator<Item = OsString>,
    posixly_correct: bool,
) -> Result<Options, clap::Error> {
    let args = preprocess_args(raw, posixly_correct);
    let mut matches = Options::command().try_get_matches_from(args)?;

    let mut order: Vec<(usize, ScriptSource)> = Vec::new();
    if let (Some(values), Some(indices)) = (
        matches.get_many::<OsString>("expressions"),
        matches.indices_of("expressions"),
    ) {
        order.extend(indices.zip(values.map(|v| ScriptSource::Expression(v.clone()))));
    }
    if let (Some(values), Some(indices)) = (
        matches.get_many::<PathBuf>("script_files"),
        matches.indices_of("script_files"),
    ) {
        order.extend(indices.zip(values.map(|v| ScriptSource::File(v.clone()))));
    }
    order.sort_by_key(|(index, _)| *index);

    let mut options = Options::from_arg_matches_mut(&mut matches)?;
    options.posix |= posixly_correct;
    options.script_order = order.into_iter().map(|(_, source)| source).collect();
    Ok(options)
}

impl Options {
    /// Extract the sed script and input file paths from the parsed options.
    ///
    /// If -e or -f was used, all positional args are files and the scripts
    /// are concatenated in command-line order. Otherwise, the first
    /// positional arg is the script and the rest are files.
    ///
    /// As in GNU sed, every `-e` script (and the positional script) is
    /// followed by a newline, so `-e 'a\' -e text` continues the `a` text
    /// into the second script, while a script file is used as it is, with a
    /// newline added only if it lacks a final one.
    pub fn script_and_files(&self) -> crate::Result<(Script, Vec<PathBuf>)> {
        let sources: Vec<ScriptSource> = if self.script_order.is_empty() {
            self.expressions
                .iter()
                .map(|e| ScriptSource::Expression(e.clone()))
                .chain(self.script_files.iter().cloned().map(ScriptSource::File))
                .collect()
        } else {
            self.script_order.clone()
        };

        if sources.is_empty() {
            // First positional arg is the script, rest are files
            let Some((first, rest)) = self.args.split_first() else {
                return Err(crate::Error::Usage(USAGE.into()));
            };
            let mut script = crate::raw::decode_os(first);
            let end = script.chars().count();
            script.push('\n');
            return Ok((
                Script::from_chunks(script, vec![end]),
                rest.iter().map(PathBuf::from).collect(),
            ));
        }

        let mut script = String::new();
        let mut chunk_ends = Vec::new();
        for source in sources {
            match source {
                // Each -e is one line of script, even an empty one, so
                // `-e 'a\' -e ''` appends an empty line (GNU); a text left
                // open by a trailing backslash continues into the next -e.
                ScriptSource::Expression(s) => {
                    script.push_str(&crate::raw::decode_os(&s));
                    chunk_ends.push(script.chars().count());
                    script.push('\n');
                }
                ScriptSource::File(path) => {
                    let text = read_script_file(&path)?;
                    script.push_str(&text);
                    if !text.ends_with('\n') {
                        // A file without a final newline ends like an -e.
                        chunk_ends.push(script.chars().count());
                        script.push('\n');
                    } else if ends_in_continuation(&text) {
                        // A file ending inside a/i/c text (`...\` + newline)
                        // ends that text with an empty line, and what follows
                        // is new commands (GNU).
                        script.push('\n');
                    }
                }
            }
        }
        Ok((
            Script::from_chunks(script, chunk_ends),
            self.args.iter().map(PathBuf::from).collect(),
        ))
    }
}

/// Whether `text` (ending in a newline) ends with a backslash-newline
/// continuation: an odd number of backslashes before the final newline.
fn ends_in_continuation(text: &str) -> bool {
    let body = &text[..text.len() - 1];
    let backslashes = body.len() - body.trim_end_matches('\\').len();
    backslashes % 2 == 1
}

fn read_script_file(path: &std::path::Path) -> crate::Result<String> {
    let mut bytes = Vec::new();
    let read = if path.as_os_str() == "-" {
        std::io::stdin().read_to_end(&mut bytes)
    } else {
        std::fs::File::open(path).and_then(|mut f| f.read_to_end(&mut bytes))
    };
    if let Err(e) = read {
        // GNU sed reads a directory as an empty script.
        if e.kind() != std::io::ErrorKind::IsADirectory {
            let msg = e.to_string();
            let msg = msg.split(" (os error").next().unwrap_or(&msg);
            return Err(crate::Error::Fatal(format!(
                "couldn't open file {}: {msg}",
                path.display()
            )));
        }
    }
    Ok(crate::raw::decode(&bytes))
}

/// Read an `-l` value the way GNU sed does (C `atoi`): leading blanks, an
/// optional sign, then digits; anything after them is ignored, no digits
/// means 0, a negative length means 0 (never wrap), and a huge one
/// saturates.
fn parse_line_length(s: &str) -> Result<usize, std::convert::Infallible> {
    let s = s.trim_start();
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let mut n: usize = 0;
    for b in digits.bytes().take_while(u8::is_ascii_digit) {
        n = n.saturating_mul(10).saturating_add(usize::from(b - b'0'));
    }
    Ok(if negative { 0 } else { n })
}

/// Pre-process raw CLI arguments to handle GNU sed's short options, which
/// clap can't express directly:
///
/// ```text
///   -i         → --in-place
///   -i.bak     → --in-place=.bak     (the suffix must be attached)
///   -ni.bak    → -n --in-place=.bak  (flags can be clustered before -i)
///   -ne p      → -n -e p
///   -nep       → -n -e p
/// ```
///
/// Values of `-e`, `-f`, `-l` and their long forms are left alone, so a
/// script that happens to start with `-i` isn't mistaken for the option,
/// and everything after `--` passes through untouched. With
/// `operands_last`, so does everything from the first operand on, and a `--`
/// is put before it.
pub fn preprocess_args(
    raw: impl IntoIterator<Item = OsString>,
    operands_last: bool,
) -> Vec<OsString> {
    // Short options that take no value and may be clustered.
    const FLAGS: &str = "nrEszub";
    // Short options whose value is the rest of the cluster or the next arg.
    const WITH_VALUE: &str = "efl";

    let mut result = Vec::new();
    let mut raw = raw.into_iter();
    if let Some(program) = raw.next() {
        result.push(program);
    }
    let mut value_next = false;

    while let Some(arg) = raw.next() {
        if value_next {
            value_next = false;
            result.push(arg);
            continue;
        }
        // Work on the decoded bytes, so arguments that aren't UTF-8 (a
        // script or `-i` suffix in Latin-1) are split like any other.
        let decoded = crate::raw::decode_os(&arg);
        let s = decoded.as_str();
        if s == "--" {
            result.push(arg);
            result.extend(raw);
            break;
        }
        if let Some(long) = s.strip_prefix("--") {
            // A long option (or an abbreviation of one, as GNU getopt
            // allows) that takes its value from the next argument.
            if !long.is_empty()
                && !long.contains('=')
                && ["expression", "file", "line-length"]
                    .iter()
                    .any(|name| name.starts_with(long))
            {
                value_next = true;
            }
            result.push(arg);
            continue;
        }
        // Anything else is an operand, `-` alone (standard input) too.
        let Some(cluster) = s.strip_prefix('-').filter(|c| !c.is_empty()) else {
            if operands_last {
                result.push("--".into());
                result.push(arg);
                result.extend(raw);
                break;
            }
            result.push(arg);
            continue;
        };

        let mut rest = cluster;
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            if c == 'i' {
                result.push(if rest.is_empty() {
                    "--in-place".into()
                } else {
                    crate::raw::to_os_string(&format!("--in-place={rest}"))
                });
                break;
            }
            if WITH_VALUE.contains(c) {
                result.push(format!("-{c}").into());
                if rest.is_empty() {
                    value_next = true;
                } else {
                    result.push(crate::raw::to_os_string(rest));
                }
                break;
            }
            if c == '-' {
                // `-n-i`: not an option, and `-` with the rest would read as
                // a long one. No long option starts with a third `-`.
                result.push(crate::raw::to_os_string(&format!("---{rest}")));
                break;
            }
            if !FLAGS.contains(c) {
                // Not one of ours: hand clap the rest of the cluster as it
                // is, so it reports (or handles, for -h/-V) the original.
                result.push(crate::raw::to_os_string(&format!("-{c}{rest}")));
                break;
            }
            result.push(format!("-{c}").into());
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn dash_in_a_cluster_is_not_an_option() {
        for list in [
            ["sed", "-E-i", "p"],
            ["sed", "-n-", "p"],
            ["sed", "-s-e", "p"],
            ["sed", "-n--in-place", "p"],
        ] {
            assert!(parse_args(args(&list), false).is_err(), "{list:?}");
        }
    }

    fn pre(list: &[&str]) -> Vec<String> {
        preprocess_args(args(list), false)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect()
    }

    #[test]
    fn posixly_correct_stops_at_the_first_operand() {
        let o = parse_args(
            args(&["sed", "-n", "-e", "p", "file", "-s", "--", "x"]),
            true,
        )
        .unwrap();
        assert!(o.quiet && o.posix && !o.separate);
        assert_eq!(o.args, args(&["file", "-s", "--", "x"]));
        let o = parse_args(args(&["sed", "p", "-n"]), true).unwrap();
        assert_eq!(o.args, args(&["p", "-n"]));
        let o = parse_args(args(&["sed", "-", "-n"]), true).unwrap();
        assert_eq!(o.args, args(&["-", "-n"]));
        let o = parse_args(args(&["sed", "-n", "--", "p"]), true).unwrap();
        assert_eq!(o.args, args(&["p"]));
    }

    #[test]
    fn a_directory_as_script_file_is_an_empty_script() {
        // GNU sed 4.9: `sed -f .` copies its input.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_script_file(dir.path()).unwrap(), "");
        assert!(read_script_file(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn debug_assert() {
        Options::command().debug_assert();
    }

    #[test]
    fn preprocess_i_flag() {
        assert_eq!(
            pre(&["sed", "-i", "s/foo/bar/", "file"]),
            vec!["sed", "--in-place", "s/foo/bar/", "file"]
        );
    }

    #[test]
    fn preprocess_i_suffix() {
        assert_eq!(
            pre(&["sed", "-i.bak", "s/foo/bar/"]),
            vec!["sed", "--in-place=.bak", "s/foo/bar/"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_suffix_and_script() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let raw = vec![
            OsString::from("sed"),
            OsString::from_vec(b"-ni.\xff".to_vec()),
            OsString::from_vec(b"-es/\xe9/e/".to_vec()),
            OsString::from("f"),
        ];
        let o = parse_args(raw, false).unwrap();
        assert!(o.quiet);
        assert_eq!(o.in_place.unwrap().as_bytes(), b".\xff");
        assert_eq!(o.args, args(&["f"]));
        match &o.script_order[0] {
            ScriptSource::Expression(e) => assert_eq!(e.as_bytes(), b"s/\xe9/e/"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn preprocess_clusters() {
        assert_eq!(
            pre(&["sed", "-ni", "p"]),
            vec!["sed", "-n", "--in-place", "p"]
        );
        assert_eq!(
            pre(&["sed", "-Ei.bak", "p"]),
            vec!["sed", "-E", "--in-place=.bak", "p"]
        );
        assert_eq!(pre(&["sed", "-nep"]), vec!["sed", "-n", "-e", "p"]);
        assert_eq!(pre(&["sed", "-ne", "p"]), vec!["sed", "-n", "-e", "p"]);
        assert_eq!(pre(&["sed", "-l5"]), vec!["sed", "-l", "5"]);
    }

    #[test]
    fn option_values_may_start_with_a_hyphen() {
        // getopt gives a required option argument the next word, whatever
        // it looks like.
        let o = parse_args(args(&["sed", "-e", "-p", "-e-q", "-f", "-"]), false).unwrap();
        assert_eq!(
            o.script_order,
            vec![
                ScriptSource::Expression("-p".into()),
                ScriptSource::Expression("-q".into()),
                ScriptSource::File("-".into()),
            ]
        );
    }

    #[test]
    fn preprocess_leaves_option_values_alone() {
        // A script or filename that looks like -i is a value, not an option.
        assert_eq!(pre(&["sed", "-e", "-ifoo"]), vec!["sed", "-e", "-ifoo"]);
        assert_eq!(
            pre(&["sed", "--expression", "-i"]),
            vec!["sed", "--expression", "-i"]
        );
        assert_eq!(
            pre(&["sed", "p", "--", "-ifile"]),
            vec!["sed", "p", "--", "-ifile"]
        );
        assert_eq!(pre(&["sed", "p", "-"]), vec!["sed", "p", "-"]);
    }

    #[test]
    fn line_length_is_read_like_atoi() {
        let len = |v: &str| {
            parse_args(args(&["sed", "-l", v, "l"]), false)
                .unwrap()
                .line_length
        };
        assert_eq!(len("5"), Some(5));
        assert_eq!(len("abc"), Some(0));
        assert_eq!(len("-5"), Some(0));
        assert_eq!(len(" 12x"), Some(12));
        assert_eq!(len("99999999999999999999999"), Some(usize::MAX));
    }

    #[test]
    fn script_chunks_join_like_gnu() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("j.sed");
        let script = |extra: &[&str], file: &str| {
            std::fs::write(&f, file).unwrap();
            let mut argv = vec!["sed", "-f", f.to_str().unwrap()];
            argv.extend_from_slice(extra);
            parse_args(args(&argv), false)
                .unwrap()
                .script_and_files()
                .unwrap()
                .0
                .to_bytes()
        };
        // A file ending in a text continuation ends the text there.
        assert_eq!(
            script(&["-e", "bar"], "a\\\nfoo\\\n"),
            b"a\\\nfoo\\\n\nbar\n"
        );
        assert_eq!(script(&[], "a\\\n"), b"a\\\n\n");
        // An escaped backslash at the end is not a continuation.
        assert_eq!(script(&[], "a foo\\\\\n"), b"a foo\\\\\n");
        // Every -e is a line of its own, even an empty one.
        let o = parse_args(args(&["sed", "-e", "a\\", "-e", ""]), false).unwrap();
        assert_eq!(o.script_and_files().unwrap().0.to_bytes(), b"a\\\n\n");
    }

    #[test]
    fn repeated_flags_are_accepted() {
        let o = parse_args(
            args(&[
                "sed", "-E", "-r", "-n", "--quiet", "-l", "3", "-l", "4", "p",
            ]),
            false,
        )
        .unwrap();
        assert!(o.extended_regexp && o.quiet);
        assert_eq!(o.line_length, Some(4));
        assert!(
            parse_args(
                args(&["sed", "--sandbox", "--sandbox", "-s", "--separate", "p"]),
                false
            )
            .is_ok()
        );
    }

    #[test]
    fn long_option_abbreviations() {
        let o = parse_args(
            args(&["sed", "--qui", "--exp", "-p", "--regexp-e", "f"]),
            false,
        )
        .unwrap();
        assert!(o.quiet && o.extended_regexp);
        assert_eq!(o.script_order, vec![ScriptSource::Expression("-p".into())]);
        assert_eq!(o.args, args(&["f"]));
        assert!(parse_args(args(&["sed", "--exp=p"]), false).is_ok());
    }

    #[test]
    fn options_after_operands() {
        let o = parse_args(args(&["sed", "p", "file", "-n"]), false).unwrap();
        assert!(o.quiet);
        assert_eq!(o.args, args(&["p", "file"]));
    }

    #[test]
    fn double_dash_ends_options() {
        let o = parse_args(args(&["sed", "p", "--", "-n"]), false).unwrap();
        assert!(!o.quiet);
        assert_eq!(o.args, args(&["p", "-n"]));
    }

    #[test]
    fn scripts_keep_command_line_order() {
        let o = parse_args(
            args(&["sed", "-f", "a.sed", "-e", "p", "-f", "b.sed"]),
            false,
        )
        .unwrap();
        assert_eq!(
            o.script_order,
            vec![
                ScriptSource::File("a.sed".into()),
                ScriptSource::Expression("p".into()),
                ScriptSource::File("b.sed".into()),
            ]
        );
    }

    #[test]
    fn empty_script_is_accepted() {
        let o = parse_args(args(&["sed", "", "file"]), false).unwrap();
        let (script, files) = o.script_and_files().unwrap();
        assert_eq!(script.to_bytes(), b"\n");
        assert_eq!(files, vec![PathBuf::from("file")]);
    }

    #[test]
    fn missing_script_is_a_usage_error() {
        let o = parse_args(args(&["sed"]), false).unwrap();
        assert!(matches!(o.script_and_files(), Err(crate::Error::Usage(_))));
    }

    #[test]
    fn unknown_option_is_an_error() {
        assert!(parse_args(args(&["sed", "--bogus", "p"]), false).is_err());
        assert!(parse_args(args(&["sed", "-k", "p"]), false).is_err());
    }
}
