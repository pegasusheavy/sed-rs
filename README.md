<div align="center">

# sed-rs

**A GNU-compatible `sed` written in Rust — drop-in CLI and embeddable library.**

[![crates.io](https://img.shields.io/crates/v/sed-rs.svg)](https://crates.io/crates/sed-rs)
[![docs.rs](https://img.shields.io/docsrs/sed-rs)](https://docs.rs/sed-rs)
[![license](https://img.shields.io/crates/l/sed-rs.svg)](#license)

</div>

`sed-rs` speaks fluent GNU [`sed`](https://www.gnu.org/software/sed/) — the same flags, the same scripting language — but ships as a single dependency-free Rust binary and a library you can call from your own code. It's built on the regex engine and atomic-write strategy of [`sd`](https://github.com/chmln/sd), wrapped in a traditional `sed` front end so it slots into existing scripts and pipelines unchanged.

```bash
echo 'hello world' | sed 's/world/rust/'      # → hello rust
sed -i.bak 's/foo/bar/g' config.txt           # in-place edit, keeps config.txt.bak
sed -n '/^ERROR/p' app.log                     # print only matching lines
```

## Why another sed?

`sd` is a great modern find-and-replace tool, but it deliberately abandons `sed` syntax. `sed-rs` goes the other way — it keeps the `sed` language you already know and the scripts you already have, while giving you:

- **No C, no system dependencies** — one self-contained Rust binary, `cargo install` and done.
- **GNU regex semantics.** Basic regular expressions (BRE) by default, extended (ERE) with `-E`/`-r` — the same dialect switch as GNU `sed`, so existing one-liners work unmodified.
- **A real library API.** The same engine that powers the CLI is exported as `sed_rs`, so you can run `sed` scripts from Rust without shelling out.

## Install

```bash
cargo install sed-rs        # installs the `sed` binary
```

From source:

```bash
git clone https://github.com/quinnjr/sed-rs.git
cd sed-rs
cargo build --release       # → target/release/sed
```

## CLI usage

```bash
# substitution (first match per line, or /g for all)
echo 'a-a-a' | sed 's/a/X/g'                   # → X-X-X

# case-insensitive, print only the changed line
sed -n 's/error/ERROR/Ip' app.log

# delete, ranges, and negation
sed '2d' file.txt                              # drop line 2
sed '2,4d' file.txt                            # drop lines 2–4
sed '/^#/d' file.txt                           # drop comment lines
sed -n '/BEGIN/,/END/p' file.txt               # print a block between markers

# multiple expressions and script files
sed -e '1d' -e 's/old/new/g' input.txt
sed -f script.sed input.txt

# in-place edit (add a suffix to keep a backup)
sed -i 's/v1/v2/g' *.yaml
sed -i.orig 's/v1/v2/g' deploy.yaml            # writes deploy.yaml.orig

# NUL-delimited records, e.g. piping from `find -print0`
find . -name '*.txt' -print0 | sed -z 's/\n/ /g'
```

### Flags

| Flag | Description |
|------|-------------|
| `-n`, `--quiet`, `--silent` | Suppress automatic printing; only `p`/`P`/`=`/`l` produce output (a script starting with a `#n` line does the same) |
| `-e SCRIPT`, `--expression=SCRIPT` | Add a script expression (repeatable) |
| `-f FILE`, `--file=FILE` | Read script from a file (repeatable; `-` reads standard input) |
| `-i[SUFFIX]`, `--in-place[=SUFFIX]` | Edit files in place; with `SUFFIX`, keep a backup |
| `-E`, `-r`, `--regexp-extended` | Use extended regular expressions (default is BRE, as in GNU sed) |
| `-s`, `--separate` | Treat input files as separate streams rather than one |
| `-z`, `--null-data`, `--zero-terminated` | Use NUL (`\0`) as the line separator |
| `-l N`, `--line-length=N` | Wrap `l` output at `N` columns (default 70; `0` never wraps) |
| `-u`, `--unbuffered` | Flush output after every line, and read standard input without reading ahead, so a later reader of a shared stdin gets the rest (`sed -u 1q; cat`) |
| `--posix` | Turn off GNU behaviour that conflicts with POSIX (`N` on the last line quits without printing, and a backslash in a bracket expression is literal, so `[\n]` is `\` or `n`); so does the `POSIXLY_CORRECT` environment variable, with which options must also come before the first file |
| `--sandbox` | Reject the `e`, `r`, `w` commands and the `e`/`w` flags of `s` |
| `--follow-symlinks` | With `-i`, edit the file a symlink points to (by default the symlink is replaced, as in GNU sed); `F` prints the name of that file |
| `-b`, `--binary` | Accepted for compatibility; files are always read as bytes |

Options work the way GNU `getopt` handles them: short flags cluster (`-ne p`, `-ni`), long options may be abbreviated (`--exp=p`), options may follow the script and file names, and `--` ends them. Scripts from `-e` and `-f` run in command-line order. A file named `-` is standard input.

> **`-i` syntax:** like GNU `sed`, the optional backup suffix attaches directly to the flag — `-i.bak` or `--in-place=.bak`. A bare `-i` edits with no backup. A `*` in the suffix stands for the file's path as given, so `-i'bak/*.orig'` writes the backup of `f` to `bak/f.orig` and that of `d/f` to `bak/d/f.orig`; the directory must exist. `-i` implies `-s`.

### Input, output and exit status

Input is processed as bytes, so files that aren't UTF-8 (or aren't text at all) go through unchanged: a `\r` before the newline stays, and a last line without a newline is written back without one. Without `-s`/`-i`, all input files form one continuous stream: line numbers keep counting across files, and `$` is the last line of the last file. With `-s` or `-i`, each file starts afresh (line numbers, hold space and ranges reset).

| Exit status | Meaning |
|-------------|---------|
| `0` | Success |
| `1` | Invalid command line, script or regex |
| `2` | An input file could not be read (sed reports it and carries on with the rest) |
| `4` | An I/O error at run time, or a branch to an undefined label |
| *N* | `q N` or `Q N` (unless an input file could not be read: then 2) |

When `q` or `Q` stops sed early, a seekable standard input (a file, as in `(sed 1q; cat) < file`) is left positioned just after the last line sed used, as GNU sed leaves it.

### Commands

| Group | Commands |
|-------|----------|
| Substitution / transliteration | `s`, `y` |
| Printing | `p`, `P`, `=`, `l [N]` |
| Deletion | `d`, `D` |
| Input | `n`, `N` |
| Hold space | `h`, `H`, `g`, `G`, `x` |
| Text | `a` (append), `i` (insert), `c` (change; on a range, the text replaces the whole range) |
| Branching | `:label`, `b`, `t`, `T` |
| Files | `r` (read file), `R` (read one line per cycle), `w` (write), `W` (write first line) |
| GNU extensions | `F` (print input file name), `e` (execute shell command), `v` (fail if the script needs a GNU `sed` newer than 4.9) |
| Control / grouping | `q [EXIT]`, `Q [EXIT]`, `z` (zap), `{ … }` |

Commands are separated by newlines or `;`. File names for `r`, `R`, `w`, `W` and `s///w` run to the end of the line, `;` included, as POSIX specifies; `w` files are created (emptied) before any input is read, and `/dev/stdout` and `/dev/stderr` are recognized.

The `s///` command supports the `g`, `p`, `i`/`I` (case-insensitive), `m`/`M` (multi-line: `^`/`$` also match around embedded newlines), `e` (run the result as a shell command), `w FILE`, and numeric *N*th-occurrence flags — and they combine, e.g. `s/x/y/2g` replaces from the 2nd match onward. In the replacement, `&` and `\0`–`\9` insert the match and its groups, and GNU's `\U`, `\L`, `\u`, `\l` and `\E` change case. An empty regex (`s//X/`, `//d`) reuses the last regex used.

> **`e` runs shell commands.** `e command` runs `command` via `sh -c` and writes its output to the stream; bare `e` runs the pattern space and replaces it with the output. Only run scripts you trust.

### Addressing

| Form | Selects |
|------|---------|
| `N` | line number `N` |
| `$` | the last line |
| `/regex/`, `\%regex%` | lines matching `regex`; append `I` to ignore case, `M` for multi-line mode (GNU) |
| `first~step` | every `step`-th line starting at `first` (GNU extension) |
| `addr1,addr2` | the inclusive range from `addr1` to `addr2` |
| `0rFILE` | `r` only: insert FILE before the first line (GNU) |
| `0,/regex/` | like `1,/regex/`, but `regex` may end the range on line 1 (GNU) |
| `addr1,+N` | `addr1` and the `N` lines after it (GNU) |
| `addr1,~N` | `addr1` up to the next line whose number is a multiple of `N` (GNU) |
| `addr!` | the negation — every line the address does *not* select |

## Library usage

Add it as a dependency:

```toml
[dependencies]
sed-rs = "3"
```

The crate is `sed-rs`; it's imported as `sed_rs`.

```rust
// One-shot: parse, run, return the result.
let out = sed_rs::eval("s/hello/world/", "hello there\n")?;
assert_eq!(out, "world there\n");
```

```rust
use sed_rs::Sed;

// Builder API — configure options, reuse across inputs.
let mut sed = Sed::new("s/foo/bar/g")?;
sed.quiet(true);                          // equivalent to -n
sed.sandbox(true);                        // equivalent to --sandbox: no e, r, w

assert_eq!(sed.eval("foo foo\n")?, "");   // quiet: nothing unless an explicit `p`
```

Scripts can run shell commands (`e`, `s///e`) and read or write files (`r`, `R`, `w`, `W`). Use `Sed::sandbox(true)` when the script comes from an untrusted source.

```rust
use sed_rs::Sed;

// Streaming: read from any Read, write to any Write — never buffers the whole input.
let sed = Sed::new("s/old/new/g")?;
let mut out = Vec::new();
sed.eval_stream(&b"old old old\n"[..], &mut out)?;
assert_eq!(out, b"new new new\n");
```

`Sed::new` parses and compiles the script eagerly, so a malformed script fails fast. For the lower-level parser and engine, see the [`command`](https://docs.rs/sed-rs/latest/sed_rs/command/) and [`engine`](https://docs.rs/sed-rs/latest/sed_rs/engine/) modules.

## Regex dialect & differences from GNU sed

Like GNU `sed`, patterns default to POSIX *basic* regular expressions (BRE): `\(...\)` groups, `\{m,n\}` is an interval, and bare `( ) { } + ? |` are literals (with the GNU extensions `\+`, `\?`, `\|`). Passing `-E`/`-r` (or `Sed::extended_regexp(true)` in the library) switches to *extended* REs, where the bare metacharacters are active. GNU's `\xHH` (hex), `\oNNN` (octal), and `\dNNN` (decimal) character escapes are interpreted in both patterns and `s///` replacements. In a pattern the character then has its usual regex meaning, as in GNU `sed`: `a\x2a` is `a*` (write `a\*` for a literal star).

Patterns are translated to Rust [`regex`](https://docs.rs/regex) syntax and matched by that engine, which is where the remaining divergences from GNU `sed` come from:

- **No backreferences in patterns.** The Rust `regex` engine is finite-automaton based, so `\1`-style backreferences *within a match* aren't available. Backreferences in the *replacement* text — `\1`, `&` — work as usual.
- **Bracket ranges go by code point.** `[a-z]` is the characters from U+0061 to U+007A, as in GNU `sed` in the C locale; in a locale like en_US.UTF-8 GNU orders ranges by the locale's collation, so `[a-z]` there can also match some uppercase or accented letters. `[=a=]` is just `a`, where such a locale adds its accented forms.
- **A match is the first one found, not the longest.** POSIX (and GNU `sed`) take the longest match at the leftmost position. The `regex` crate takes the first alternative that succeeds there, and makes each `*`, `?` or `{m,n}` as long as it can from left to right. The results differ in two cases:
  - An earlier alternative matches less than a later one: `echo ab | sed -E 's/a|ab/X/'` gives `Xb` here and `X` in GNU `sed`. Put the longer alternative first (`ab|a`) to get the POSIX result.
  - A repeated or optional piece takes text that an optional piece after it needs: `echo aab | sed 's/a*\(ab\)*/X/'` gives `Xb` here and `X` in GNU `sed`. Spell the cases out, longest first, to get the POSIX result (`sed -E 's/a*(ab)+|a*/X/'`).
- **Repeated bytes of a character.** An optional or repeated first byte of a character, in a pattern that GNU `sed` matches by characters (`s/\xc3*\xa9/x/I` on `é`), can match here where GNU finds nothing or a different length. Byte patterns without `*`, `\?`, `\+` or an interval agree.
- **Very large intervals can be refused.** One compiled regex may take up to 256 MiB, so a Unicode class repeated thousands of times (`\w\{1,10000\}`) is an error here, while GNU `sed` allows up to 32767. With `--sandbox` the limits are 10 MiB for one regex and 64 MiB for the whole script.
- **`\dNNN` needs digits.** A bare `\d` (no digits following) keeps the Rust regex meaning of "any digit"; GNU `sed` matches a `d`.
- **No locales.** Text is always treated as UTF-8 (bytes that aren't UTF-8 pass through untouched), and `\w`, `[[:alpha:]]` and the other classes cover Unicode, as in GNU `sed` in a UTF-8 locale. `l` shows printable ASCII as it is and every other byte, UTF-8 included, as `\ooo`, as GNU `sed` does. Bytes that aren't UTF-8 are matched only by naming them outside a bracket expression (`\xff`), never by `.` or a bracket expression, as in GNU `sed` in a UTF-8 locale: in a bracket, escaped bytes that form a UTF-8 character stand for it (`[\xc3\xa9]` is `[é]`), a byte that doesn't matches nothing, and such a byte as a range endpoint (`[\x80-\xff]`) is an "Invalid collation character" error.
- **Bytes that aren't UTF-8 are never part of a word.** `\b`, `\B`, `\<` and `\>` see a word boundary between a letter and such a byte. GNU `sed` reads the byte as the Latin-1 character for this purpose, so `s/\bcaf\b/X/` leaves a Latin-1 `café` alone there.
- **`--posix` only changes conflicting behaviour.** GNU extensions (`0~2` addresses, the `I` and `M` flags, `\w`, `\+`, `\U`, `T`, `F`, `z`, ...) still work with it; GNU `sed` rejects most of them or reads them differently.
- **`^` and `$` match only at the ends of the pattern space** unless `M` is given, as POSIX says. After `N`, GNU `sed` also lets some patterns match them at an embedded newline (`s/a$\nb/X/` with `-E`, but not `s/(a$)\nb/X/`).
- **Case conversion goes past a NUL byte.** GNU's `\U`, `\L`, `\u` and `\l` stop converting at a NUL in the text.
- **`F` always names the file the line came from.** When a `$` address has been checked on a file's last line, GNU `sed` prints the name of the next file instead.
- **A missing final newline stays with its file.** Under `-s` and `-i` each file starts with an empty hold space. If an unterminated last line went into it with `x`, GNU `sed` empties it but still drops the newline from the hold space's first use in the next file.
- **Blocks nest at most 200 deep.** Deeper `{` nesting is an error.
- **No `--debug`.** GNU's `--debug` option is not implemented.
- **Error messages** say what is wrong but not where (GNU adds `-e expression #1, char N:`).

## Building & testing

```bash
cargo build --release        # optimized binary (LTO, stripped) at target/release/sed
cargo test                   # unit + doc tests
cargo clippy --all-targets   # lints
```

## Acknowledgements

Built on ideas and code adapted from [`sd`](https://github.com/chmln/sd) by [Gregory](https://github.com/chmln) (MIT). `sed-rs` draws on `sd`'s regex-replacement mapping, escape-sequence handling, and atomic file writes. See [LICENSE-MIT](LICENSE-MIT) for full attribution.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT License](LICENSE-MIT) at your option.

Copyright © 2026 Joseph R. Quinn
