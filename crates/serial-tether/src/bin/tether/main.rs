//! tether — the client. A terminal for people, one-shot commands for scripts
//! and AI agents; both talk to the same `tetherd`.
//!
//! Exit codes are defined by `CliError::describe` in rpc.rs.

mod background;
mod cli;
mod commands;
#[path = "../../shared/config.rs"]
mod config;
mod connect;
mod exec;
mod output;
#[path = "../../shared/ports.rs"]
mod ports;
#[cfg(unix)]
mod pty;
mod reset;
mod rpc;
mod shell;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{is_stream, rewrite_argv_for_path_shorthand, Cli};
use crate::connect::run;

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().collect();
    rewrite_argv_for_path_shorthand(&mut argv);
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(e) => {
            // clap's own exit code for a bad command line is 2, which here
            // means a protocol error. `--help` / `--version` land here too.
            let _ = e.print();
            return if e.use_stderr() { ExitCode::from(1) } else { ExitCode::SUCCESS };
        }
    };
    // Streams have no place for a JSON error object.
    let json = cli.json && cli.cmd.as_ref().is_some_and(|c| !is_stream(c));
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let code = match runtime.block_on(run(cli)) {
        Ok(()) => 0,
        Err(e) => e.report(json),
    };
    // The shell's stdin thread may still sit in a read; don't wait for it.
    runtime.shutdown_background();
    ExitCode::from(code)
}
