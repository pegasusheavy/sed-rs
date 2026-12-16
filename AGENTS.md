# AGENTS.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

`sed-rs` is a GNU-compatible `sed` (stream editor) shipped as both a CLI binary (`sed`) and a library crate (`sed_rs`). It uses the Rust `regex` engine (`regex::bytes`) for all matching and processes input as bytes, so non-UTF-8 input, `\r\n` line ends and a missing final newline all survive unchanged. GNU sed 4.9 is the reference: when behaviour is in doubt, compare with `/usr/bin/sed`. Like GNU sed, patterns default to BRE and `-E`/`-r` switch to ERE: `bre.rs` translates either sed dialect into Rust regex syntax before compilation (including GNU's `\xHH`/`\oNNN`/`\dNNN` character escapes). Backreferences inside patterns are unsupported (finite-automaton engine). Regex-replacement mapping, escape handling, and atomic file writes are adapted from [`sd`](https://github.com/chmln/sd).

## Commands

```bash
cargo build                          # debug build
cargo build --release                # release binary at target/release/sed (LTO + stripped)
cargo test                           # all unit tests
cargo test eval_global               # single test by name
cargo test --doc                     # run the doctests in lib.rs / README examples
cargo clippy --all-targets           # lint
cargo fmt                            # format
```

Tests live inline in `#[cfg(test)] mod tests` at the bottom of each source file (no `tests/` integration dir). `engine.rs` holds the bulk and uses `run_sed(script, input)` / `run_sed_opts(...)` helpers, plus `run_bytes`, `run_with(script, input, Options)` and `run_files(script, &[paths], Options)` (multi-file runs returning output and exit status) — add new behavioral tests there alongside them, with expectations taken from GNU sed.

## Architecture

The pipeline is three stages, mirrored by three modules:

1. **`command.rs` — parse.** `command::parse(script) -> Vec<SedCommand>` hand-rolls a char-by-char `Parser` (no parser library). Produces an AST: each `SedCommand` is an `AddressRange` + a `Command` enum variant. Blocks (`{...}`) nest as `Command::Block(Vec<SedCommand>)`. This is pure syntax — no regexes are compiled here, patterns stay as `String`.

2. **`engine.rs` — compile + execute.** `Engine::new(commands, &Options)` runs the `Compiler`, which (a) compiles every regex once into `Engine::regexes` (addresses and `s` hold an index; `None` is the empty regex, meaning "last regex used"), (b) **flattens nested `Block`s into a flat `Vec<CompiledCommand>` using `ScopeStart`/`ScopeEnd` markers** rather than keeping the tree, (c) resolves branch labels to command indices (an undefined label is an error), and (d) collects `w` file names so they are opened and truncated once per run. The flat vector with an instruction pointer is what makes branching and the `D` "restart script" semantics implementable as index jumps.

   Execution is the classic sed cycle in `process_input`: read line → pattern space → walk commands → auto-print (unless `quiet`) → flush `append_queue`. `Input` reads lines from all sources as one stream with one line of lookahead (for `$`); with `-s`/`-i` each file gets its own `Input` and a fresh `State`. Per-stream mutable state (`pattern_space`, `chomped`, `hold_space`, `line_number`, `last_sub_success`, `range`, `last_regex`) lives in `State`; per-run state (`w` writers, `R` readers, unreadable-input flag) in `RunCtx`. `Output` tracks a missing final newline so the next write supplies it, as GNU does. Control flow between commands is the `Flow` enum (`Continue` / `Jump` / `EndCycle` / `Delete` (`d`, `c`) / `RestartScript` (`D`) / `Quit`).

   Entry points: `run(&files)` (stream to stdout; `-` is stdin; returns the exit status), `run_in_place(&files, suffix)` (per-file, writes to a `tempfile::NamedTempFile` in the same dir, with optional backup), and `process_stream<R,W>` (the library core). Nothing in the engine calls `process::exit`: `q`/`Q` exit codes are returned.

3. **`cli.rs` — argument handling.** clap `derive` `Options`, parsed by `parse_args` (from `args_os`, so file names need not be UTF-8). `-i`/`-iSUFFIX` can't be expressed in clap (optional attached value on a short flag), so **`preprocess_args` rewrites `argv` before clap sees it**: it splits short-option clusters (`-ni.bak` → `-n --in-place=.bak`, `-nep` → `-n -e p`), skips the values of `-e`/`-f`/`-l`, and stops at `--`. Options may follow operands (GNU permutation). `parse_args` records the `-e`/`-f` order in `script_order`; `script_and_files()` concatenates them into a `command::Script` (each `-e` followed by a newline, as GNU does), otherwise the first positional arg is the script and the rest are files.

   **`raw.rs`** lets scripts hold bytes that aren't UTF-8: `decode` maps them to private-use characters (U+10FF00 + byte) that the regex translator, replacements, `y`, text and file names turn back into bytes.

`lib.rs` wraps stages 1–2 in the public API: `eval(script, input)` one-shot, and the `Sed` builder (`.quiet()`, `.null_data()`, `.extended_regexp()`, `.sandbox()`, `.eval()`/`.eval_bytes()`/`.eval_stream()`). `Sed::new` parses + compiles eagerly to surface script errors immediately, but re-parses on each `eval*` call. Replacement text is pre-compiled by `compile_replacement` in `engine.rs` (escapes decoded once into `ReplacePart` literals, group refs and `\U`/`\L`-style case operations); `error.rs` is a `thiserror` enum whose `exit_code()` gives GNU's statuses: `1` for a bad command line, script or regex, `4` for run-time I/O errors and undefined labels. An unreadable input file is not an error: it is reported, skipped, and makes the final status `2`.

## Conventions

- Edition 2024, MSRV 1.85 (`Cargo.toml`). Keep both in sync if bumping.
- When adding a new sed command: add the `Command` variant + parsing in `command.rs`, a matching `CompiledCommand` variant + compile arm in `flatten_and_compile`, the execution arm in `process_stream`, a row in the README command table, and a test in `engine.rs`.
- Dual-licensed MIT OR Apache-2.0; `sd`-derived code must retain attribution (see README acknowledgements + LICENSE-MIT).
