use std::io::{self, Write};
use std::process;

use sed_rs::cli;
use sed_rs::engine;
use sed_rs::{Error, Result};

/// The status a shell reports for a process killed by SIGPIPE (128 + 13).
const BROKEN_PIPE_STATUS: i32 = 141;

fn main() {
    let posixly_correct = std::env::var_os("POSIXLY_CORRECT").is_some();
    let options = match cli::parse_args(std::env::args_os(), posixly_correct) {
        Ok(options) => options,
        Err(e) => {
            // `--help` and `--version` print to stdout and succeed; any
            // other command-line error is a usage error (status 1).
            let printed = e.print().and_then(|()| io::stdout().flush());
            process::exit(match printed {
                _ if e.use_stderr() => 1,
                Ok(()) => 0,
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => BROKEN_PIPE_STATUS,
                Err(_) => 4,
            });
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
            let _ = writeln!(io::stderr(), "{msg}");
            1
        }
        Err(e) => {
            let _ = writeln!(io::stderr(), "sed: {e}");
            e.exit_code()
        }
    };
    process::exit(code);
}

fn run(options: &cli::Options) -> Result<i32> {
    let (script, files) = options.script_and_files()?;

    let mut options = options.clone();
    options.quiet |= script.requests_quiet();

    let commands = script.parse()?;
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
