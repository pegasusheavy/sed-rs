use std::io;
use std::process;

use sed_rs::cli;
use sed_rs::command;
use sed_rs::engine;
use sed_rs::{Error, Result};

/// The status a shell reports for a process killed by SIGPIPE (128 + 13).
const BROKEN_PIPE_STATUS: i32 = 141;

fn main() {
    let options = match cli::parse_args(std::env::args_os()) {
        Ok(options) => options,
        Err(e) => {
            // `--help` and `--version` print to stdout and succeed; any
            // other command-line error is a usage error (status 1).
            let code = if e.use_stderr() { 1 } else { 0 };
            let _ = e.print();
            process::exit(code);
        }
    };

    let code = match run(&options) {
        Ok(code) => code,
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => {
            // The reader went away (`sed ... | head`): stop quietly, as a
            // C sed killed by SIGPIPE would.
            BROKEN_PIPE_STATUS
        }
        Err(Error::Usage(msg)) => {
            eprintln!("{msg}");
            1
        }
        Err(e) => {
            eprintln!("sed: {e}");
            e.exit_code()
        }
    };
    process::exit(code);
}

fn run(options: &cli::Options) -> Result<i32> {
    let (script, chunk_ends, files) = options.script_chunks_and_files()?;

    let mut options = options.clone();
    options.quiet |= command::script_requests_quiet(&script);
    options.posix |= std::env::var_os("POSIXLY_CORRECT").is_some();

    let commands = command::parse_chunks(&script, &chunk_ends)?;
    let engine = engine::Engine::new(commands, &options)?;

    match options.in_place {
        Some(ref suffix) => {
            if files.is_empty() {
                return Err(Error::Fatal("no input files".into()));
            }
            engine.run_in_place(&files, suffix)
        }
        None => engine.run(&files),
    }
}
