//! tether — non-interactive CLI for agents and shell scripts.
//!
//! Exit codes (uniform across subcommands):
//!   0   ok / matched
//!   1   usage error (clap)
//!   2   protocol / RPC error (other JSON-RPC errors)
//!   3   connection error (failed to dial the socket)
//!   4   device disconnected
//!   5   buffer overflow (`max_bytes` exceeded)
//!   6   lock contention (`preempt=fail` clash)
//!   7   unauthorized (TCP auth token missing or wrong)
//!   8   exec ran but the device shell reported no numeric status
//!       (non-POSIX console; see docs/EXEC_NONPOSIX_SHELLS.md)
//!   124 timeout (coreutils convention)

mod cli;
mod commands;
mod connect;
mod exec;
mod output;
#[cfg(unix)]
mod pty;
mod reset;
mod rpc;
mod shell;

use std::process::ExitCode;

use clap::Parser;

use crate::cli::{rewrite_argv_for_path_shorthand, Cli};
use crate::connect::run;
use crate::rpc::CliError;

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().collect();
    rewrite_argv_for_path_shorthand(&mut argv);
    let cli = Cli::parse_from(argv);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result = runtime.block_on(run(cli));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // `exec` mirrors the device command's status. No extra message — the
        // captured output already went to stdout.
        Err(CliError::RemoteExit(code)) => ExitCode::from(code),
        Err(CliError::Timeout(_)) => ExitCode::from(124),
        Err(CliError::DeviceDisconnected) => ExitCode::from(4),
        // 5/6 used to exit silently, which reads as "nothing happened" in a
        // terminal. One line each so a human (or an agent's stderr capture)
        // can tell why the command failed without memorising exit codes.
        Err(CliError::BufferOverflow) => {
            eprintln!(
                "tether: buffer overflow — no match within the search window (1 MiB of output)"
            );
            ExitCode::from(5)
        }
        Err(CliError::LockContention) => {
            eprintln!(
                "tether: device is locked by another session (flashing?) — try again after it unlocks"
            );
            ExitCode::from(6)
        }
        Err(CliError::Unauthorized(msg)) => {
            eprintln!("tether: unauthorized: {msg}");
            ExitCode::from(7)
        }
        // The command ran but the device shell didn't hand back a numeric
        // status. `print_exec_result` already printed the output and the
        // one-line hint; just carry the distinct exit code.
        Err(CliError::UnknownExecStatus) => ExitCode::from(8),
        Err(CliError::Protocol(msg)) => {
            eprintln!("protocol error: {msg}");
            ExitCode::from(2)
        }
        Err(CliError::Connection(msg)) => {
            // The message itself is already self-contained (multi-line) for
            // the common cases — print it verbatim instead of mashing it on
            // one line behind a "connection error:" prefix.
            if msg.contains('\n') {
                eprintln!("{msg}");
            } else {
                eprintln!("tether: connection error: {msg}");
            }
            ExitCode::from(3)
        }
    }
}
