//! Command-line surface: flags, subcommands, help text.

use clap::{Parser, Subcommand};

use crate::history::{parse_time, Query};
use crate::rpc::CliError;

/// The command list, grouped by who reaches for it. Replaces clap's flat list
/// of every subcommand; a test checks that none is missing.
const HELP_TEMPLATE: &str = "\
{about}

{usage-heading} {usage}

For people:
  (none)        Interactive terminal; finds the daemon or the USB port itself
  tail          Follow the output, read-only
  status        What is connected, and who is using it

For scripts and AI agents (add --json for structured results):
  exec          Run a command: prints its output, exits with its status
  log           Print what the device has output so far, or hours ago (--since 8h)
  agents        Print the one-page guide for AI agents

When `exec` doesn't fit (no prompt, boot menus, raw bytes):
  run           Send, then wait for a pattern, in one step
  send, expect  The two halves of `run`
  sync          Press Enter and report the prompt

Ports and settings:
  ports         Serial ports on the daemon's machine
  list-devices  Devices this daemon manages
  config        Show or change baud rate, parity, ...
  pty           Lend the device to another tool as a virtual serial port
  disconnect, connect, reconnect    Release, retake or reopen the port
  shell         The interactive terminal, by name

Board control:
  reset         Reset the board through DTR/RTS
  break, dtr, rts, lines            Drive or read single lines

Options:
{options}{after-help}";

const HELP_FOOTER: &str = "\
Examples:
  tether /dev/ttyUSB0              open a port and start typing (quit: Ctrl-A Q)
  tether exec \"uname -a\"          from another terminal, at the same time
  tether -d board1 exec \"help\"    pick a device when there are several

`tether <command> --help` has the details. Guides and reference:
  https://github.com/hulryung/serial-tether/tree/main/docs";

/// Printed by `tether agents`. `docs/AGENT_USAGE.md` is the same text; a test
/// keeps the two identical.
pub const AGENTS_GUIDE: &str = include_str!("agent_guide.md");

#[derive(Parser, Debug)]
#[command(
    name = "tether",
    version,
    about = "tether — share any serial port with humans, scripts, and AI agents",
    help_template = HELP_TEMPLATE,
    after_help = HELP_FOOTER
)]
pub struct Cli {
    /// Daemon to use: a socket path, or tcp://HOST:PORT.
    ///
    /// Default: `/tmp/tetherd.sock`, or `/tmp/tetherd-<NAME>.sock` if
    /// `--name` is set; if nothing listens there, the only other daemon
    /// running on this machine (such as the one behind an open
    /// `tether /dev/ttyUSB0`). `TETHER_SOCKET` sets it for a whole session.
    #[arg(short = 's', long, global = true, conflicts_with = "name", help_heading = "Endpoint")]
    pub socket: Option<String>,

    /// Connect to the named daemon at `/tmp/tetherd-<NAME>.sock`.
    ///
    /// Convenience alias when `tetherd` was started with the same `--name`.
    /// Mutually exclusive with `--socket` (use `-s tcp://...` for TCP).
    #[arg(long, global = true, value_name = "NAME", help_heading = "Endpoint")]
    pub name: Option<String>,

    /// Device to use; needed only if the daemon manages several.
    ///
    /// `tether list-devices` shows the ids. Distinct from `--name` (which selects which *daemon*).
    /// `TETHER_DEVICE` sets it for a whole session.
    #[arg(short = 'd', long, global = true, value_name = "ID", help_heading = "Device target")]
    pub device_id: Option<String>,

    /// Print JSON instead of text.
    ///
    /// If tether itself fails, that is an object with an `error` field. Never
    /// prompts.
    #[arg(long, global = true, help_heading = "Output")]
    pub json: bool,

    /// Auto-reconnect + retry once on a `device_disconnected` reply.
    ///
    /// Useful for long-running scripts that should ride out a USB
    /// hiccup. Off by default.
    #[arg(long, global = true, help_heading = "Output")]
    pub auto_reconnect: bool,

    /// Never ask which port or device; fail instead.
    ///
    /// `exec`, `run`, `send`, `expect`, `log` and anything with `--json` never
    /// ask anyway. Setting `TETHER_NONINTERACTIVE=1` does the same.
    #[arg(long, global = true, help_heading = "Output")]
    pub no_interactive: bool,

    /// Auth token for a tcp:// daemon.
    #[arg(long, global = true, env = "TETHER_AUTH_TOKEN", hide_env_values = true, help_heading = "TCP auth")]
    pub auth_token: Option<String>,

    /// Open this port for the duration of the command.
    ///
    /// Starts a private `tetherd`, runs the command (or shell), then shuts the
    /// daemon down. `tether /dev/ttyUSB0` is short for `-D /dev/ttyUSB0`. If a
    /// daemon already has the port, that one is used instead.
    /// Cannot be combined with `-s tcp://...` or an explicit `-s` socket.
    ///
    /// Accepts the same inline settings as `tetherd -D`, including console
    /// personality: `-D /dev/ttyUSB0,shell=uboot,prompt='=> '` makes `exec`
    /// use CR-only framing and `run`'s `-u` default to the prompt.
    #[arg(short = 'D', long, global = true, value_name = "DEVICE", help_heading = "Standalone mode")]
    pub device: Option<String>,

    /// Baud rate for a port opened with `-D`.
    // Not `global`, so that `config` can have a `--baud` of its own.
    #[arg(short = 'b', long, default_value_t = 115200, help_heading = "Standalone mode")]
    pub baud: u32,

    /// With `-D`: also let other machines connect.
    ///
    /// Lets a remote client (e.g. an AI agent in a Lima VM) attach to the
    /// same device for the duration of your local session. Bare `--tcp`
    /// listens on 0.0.0.0:5557; for a custom bind use the equals form:
    /// `--tcp=127.0.0.1:5557` (the equals is required so `--tcp` followed
    /// by a subcommand name like `status` isn't mis-parsed as the value).
    /// Has no effect without `-D` (or the bare-path shorthand).
    /// Auth token: pass `--auth-token`, or one is auto-generated and printed
    /// on stderr before the shell starts. **The TCP listener dies when you
    /// quit** — remote clients see their connection drop.
    #[arg(
        long,
        global = true,
        value_name = "HOST:PORT",
        num_args = 0..=1,
        default_missing_value = "0.0.0.0:5557",
        require_equals = true,
        help_heading = "Standalone mode"
    )]
    pub tcp: Option<String>,

    /// If no subcommand is given, drops into the interactive shell.
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

/// The flags of `log` that make it read the log file.
#[derive(clap::Args, Debug, Clone, Default)]
#[command(next_help_heading = "From the log file")]
pub struct LogFileArgs {
    /// From this time on: 30m, 8h, 2d (ago), 03:00, "2027-01-03 03:00".
    #[arg(long, value_name = "TIME", conflicts_with = "from_seq")]
    pub since: Option<String>,
    /// Up to this time.
    #[arg(long, value_name = "TIME", conflicts_with = "from_seq")]
    pub until: Option<String>,
    /// Only lines that match this regex ("(?i)" ignores case).
    #[arg(long, value_name = "REGEX", conflicts_with = "from_seq")]
    pub grep: Option<String>,
    /// Use the log file without any of the above: the last 100 lines, or -n.
    #[arg(long, conflicts_with = "from_seq")]
    pub history: bool,
}

impl LogFileArgs {
    pub fn wanted(&self) -> bool {
        self.history || self.since.is_some() || self.until.is_some() || self.grep.is_some()
    }

    /// `-n`, or 100 if nothing else limits how much there is.
    pub fn line_limit(&self, lines: Option<usize>) -> Option<usize> {
        lines.or(if self.since.is_none() && self.grep.is_none() { Some(100) } else { None })
    }

    pub fn query(&self) -> Result<Query, CliError> {
        let time = |t: &Option<String>| {
            t.as_ref().map(|t| parse_time(t, chrono::Local::now())).transpose().map_err(CliError::Usage)
        };
        let grep = self.grep.as_ref().map(|g| regex::Regex::new(g)).transpose();
        Ok(Query {
            since: time(&self.since)?,
            until: time(&self.until)?,
            grep: grep.map_err(|e| CliError::Usage(format!("--grep: {e}")))?,
            ..Default::default()
        })
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum Cmd {
    // ──────── Interactive ────────
    /// Interactive raw-mode shell (Ctrl-A Q to quit; Ctrl-A ? for help).
    ///
    /// Forwards stdin to the device; renders live device output to stdout.
    /// Ctrl-A is the escape prefix:
    ///   Ctrl-A Q      quit
    ///   Ctrl-A C      show live serial config
    ///   Ctrl-A V      list available serial ports
    ///   Ctrl-A B      send BREAK pulse
    ///   Ctrl-A D      toggle DTR
    ///   Ctrl-A R      toggle RTS
    ///   Ctrl-A L      show modem status (CTS / DSR / RI / DCD)
    ///   Ctrl-A ?      help
    ///   Ctrl-A Ctrl-A send a literal Ctrl-A to the device
    Shell {
        /// Replay buffer position when attaching.
        #[arg(long, default_value = "now", value_parser = ["start", "now"])]
        from: String,
    },
    /// Stream live device output to stdout, like `tail -f` (Ctrl-C to stop).
    ///
    /// Read-only: doesn't take the writer lock, so it runs alongside `send` /
    /// `exec` / `shell` and other tails. Device data goes to stdout (redirect
    /// it for a clean log); connect/disconnect events go to stderr.
    Tail {
        /// Where to start: `now` = only new output from here; `start` = replay
        /// what's still in the daemon's buffer first, then follow.
        #[arg(long, default_value = "now", value_parser = ["now", "start"])]
        from: String,
    },
    /// Print what the device has output so far, and exit.
    ///
    /// Reads the daemon's buffer (64 KiB by default), so it also shows what
    /// came before you looked: a boot log, a crash. Never touches the device.
    /// `tail` is the one that keeps following.
    ///
    /// For anything older, `--since`, `--until`, `--grep` and `--history` read
    /// the log file instead. It has the time of every line, what was typed and
    /// by whom, and when the port came and went, and it outlives the daemon:
    ///   tether log --since 8h --grep '(?i)panic|error'
    ///   tether log --since 03:10 --until 03:15
    Log {
        /// Only the last N lines [default: 100, or all with --from-seq].
        #[arg(short = 'n', long)]
        lines: Option<usize>,
        /// Only output after this position: `end_seq` from an earlier `--json`
        /// result, or `sent_at_seq` from `send`.
        #[arg(long, value_name = "SEQ")]
        from_seq: Option<u64>,
        /// At most this much; older output is dropped first.
        #[arg(long, default_value_t = 65536)]
        max_output_bytes: u64,
        #[command(flatten)]
        file: LogFileArgs,
    },
    /// Send CR and wait until the device goes idle; print the last line as a
    /// prompt candidate.
    Sync {
        /// Treat the device as idle once this many ms pass with no new output.
        #[arg(long, default_value_t = 300)]
        idle_ms: u32,
        /// Give up after this many ms if the device never goes idle.
        #[arg(long, default_value_t = 2000)]
        timeout_ms: u32,
    },

    // ──────── Scripted RPCs ────────
    /// Send data to the device. Does not wait for a response.
    Send {
        /// Bytes to send (see --base64 / --newline).
        data: String,
        /// Treat `data` as base64.
        #[arg(long)]
        base64: bool,
        /// Append a line terminator to the data before sending.
        #[arg(long, default_value = "none", value_parser = ["none", "lf", "cr", "crlf"])]
        newline: String,
    },
    /// Wait until a pattern appears in the device output.
    Expect {
        /// Pattern to wait for (regex by default; use --literal for a fixed string).
        pattern: String,
        /// Give up waiting for the pattern after this many ms.
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u32,
        /// Match `pattern` as a literal string instead of a regex.
        #[arg(long)]
        literal: bool,
        /// Strip ANSI escape sequences before matching.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        strip_ansi: bool,
        /// Cap the captured pre-match output; keep only the last N bytes.
        #[arg(long, default_value_t = 8192)]
        max_output_bytes: u64,
        /// Search from this position instead of from now. Pass the
        /// `sent_at_seq` that `send` printed, or a reply that arrives before
        /// `expect` starts is missed.
        #[arg(long, value_name = "SEQ")]
        from_seq: Option<u64>,
    },
    /// Atomic send + expect executed on the server (holds the writer lock).
    ///
    /// Exits 0 as soon as --until matches, whatever the command did: `run`
    /// does not know the command's own status, so an unknown or failing
    /// command still exits 0. Use `exec` when you need the device's status.
    Run {
        /// Data/command to send before waiting for --until.
        data: String,
        /// Pattern that ends the wait (regex by default; see --literal).
        ///
        /// Leave it out to run a command at the prompt: it defaults to the
        /// device's `prompt=`, or to the prompt the console is sitting at.
        #[arg(short = 'u', long)]
        until: Option<String>,
        /// Give up waiting for --until after this many ms.
        ///
        /// Counted from when the command is sent. Time spent queued behind
        /// another client's `run`/`exec`/`lock` is not included, so the call
        /// can take longer; use `--preempt fail` to not queue at all.
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u32,
        /// Match --until as a literal string instead of a regex.
        #[arg(long)]
        literal: bool,
        /// Strip ANSI escape sequences before matching.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        strip_ansi: bool,
        /// Strip the echoed command line from the response.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        strip_echo: bool,
        /// Cap the captured output; keep only the last N bytes.
        #[arg(long, default_value_t = 8192)]
        max_output_bytes: u64,
        /// Behaviour when the writer lock is contended.
        #[arg(long, default_value = "queue", value_parser = ["queue", "fail", "force"])]
        preempt: String,
        /// Append a line terminator to the data before sending.
        /// Defaults to the device's `newline=`; else `cr` without `-u`, and
        /// `none` with it. Consoles want `cr`. Never use `crlf` toward U-Boot:
        /// CR runs the line, and the trailing LF runs it again.
        #[arg(long, value_parser = ["none", "lf", "cr", "crlf"])]
        newline: Option<String>,
    },
    /// Run a command on the device: prints its output, exits with its status.
    ///
    /// Like `ssh host cmd`. The prompt and the echoed command are not part of
    /// the output. Works at a Linux shell, U-Boot, NuttX, and consoles that
    /// only have a prompt (ESP-IDF, Zephyr, monitors); the kind is recognised
    /// from the device's output, or set with `shell=` on the daemon.
    ///
    /// Exits 8 if the console has no exit status to report: the command ran
    /// and the output is complete, but whether it worked is for you to read.
    /// With `--json`: `{output, exit_code, duration_ms, truncated}`, where
    /// `exit_code` is then null.
    Exec {
        /// The command line to run.
        data: String,
        /// Give up if the command hasn't finished after this many ms.
        ///
        /// Counted from when the command is sent. Time spent queued behind
        /// another client's `run`/`exec`/`lock` is not included, so the call
        /// can take longer; use `--preempt fail` to not queue at all.
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u32,
        /// Strip ANSI escapes from the captured output.
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        strip_ansi: bool,
        /// Cap the captured output; keep only the last N bytes.
        #[arg(long, default_value_t = 65536)]
        max_output_bytes: u64,
        /// Behaviour when the writer lock is contended.
        #[arg(long, default_value = "queue", value_parser = ["queue", "fail", "force"])]
        preempt: String,
        /// Line terminator used to submit the command. Serial consoles usually
        /// want `cr` (the default). A device with `shell=uboot` always forces
        /// `cr` regardless of this flag — `crlf`/`lf` double-execute U-Boot's
        /// CLI. Otherwise resolves to the flag, then the device's `newline=`,
        /// then `cr`.
        #[arg(long, value_parser = ["lf", "cr", "crlf"])]
        newline: Option<String>,
    },

    // ──────── Inspection ────────
    /// Show daemon status.
    Status,
    /// List all devices managed by the daemon.
    ///
    /// AI-agent tip: pair with `--json`. Output also tells you which id is
    /// the default (used when `--device` is omitted on single-device daemons).
    #[command(name = "list-devices")]
    ListDevices,
    /// List serial ports the daemon machine knows about.
    ///
    /// AI-agent tip: pass `--json` to get a stable schema. Returns an empty
    /// `ports` array on platforms that can't enumerate (e.g. restricted
    /// containers).
    Ports,
    /// Print a ready-to-use cookbook for AI agents and exit (no daemon needed).
    ///
    /// Tell an agent to run `tether agents` first — it prints the canonical
    /// commands (`-d <id> exec …`), the non-interactive contract, exit codes,
    /// and the common pitfalls. The output is also fine to paste into an
    /// `AGENTS.md` / `CLAUDE.md` block.
    Agents,
    /// Show or change the live serial configuration.
    ///
    /// With no flags: prints the current device settings.
    /// With one or more of --baud/--data-bits/--parity/--stop-bits/--flow:
    /// applies the partial update via `set_device` and prints the new state.
    Config {
        /// New baud rate (e.g. 9600, 115200, 921600).
        #[arg(long)]
        baud: Option<u32>,
        /// 5, 6, 7, or 8.
        #[arg(long, value_parser = clap::value_parser!(u8).range(5..=8))]
        data_bits: Option<u8>,
        /// none | odd | even.
        #[arg(long, value_parser = ["none", "odd", "even"])]
        parity: Option<String>,
        /// 1 or 2.
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2))]
        stop_bits: Option<u8>,
        /// none | software | hardware.
        #[arg(long = "flow", value_parser = ["none", "software", "hardware"])]
        flow_control: Option<String>,
    },

    // ──────── Line control (tio-parity) ────────
    /// Send a serial BREAK pulse to the device.
    Break {
        /// Break duration. Default 250ms (matches tio).
        #[arg(long, default_value_t = 250)]
        duration_ms: u32,
    },
    /// Drive the DTR (Data Terminal Ready) output line.
    Dtr {
        /// `on` asserts the line; `off` deasserts.
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Drive the RTS (Request To Send) output line.
    Rts {
        /// `on` asserts the line; `off` deasserts.
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Read the modem status lines: inputs (CTS / DSR / RI / DCD) and the
    /// current state of the outputs (DTR / RTS).
    Lines,
    /// Reset the board by driving a DTR/RTS sequence on the *real* port.
    ///
    /// Use this for flashing through a shared/virtual port: a PTY can't carry
    /// modem control, so a flashing tool's DTR/RTS auto-reset won't pass through
    /// `pty=`. Run `reset` against the device to drive the reset here, then
    /// flash with the tool's no-auto-reset option (e.g. esptool
    /// `--before no_reset`) pointed at `/tmp/tether-<id>.pty`.
    ///
    /// Give a preset or an explicit `--seq`. Line state `1` = asserted, `0` =
    /// deasserted; `dtr=..+rts=..` changes both at once; `wait=<ms>` sleeps.
    /// The daemon runs the whole sequence itself. Example:
    ///   tether -d esp reset --esp32-run        # just reboot the board
    ///   tether -d esp reset --seq "dtr=0+rts=1 wait=100 dtr=1+rts=0 wait=50 dtr=0"
    ///
    /// Not available under hardware flow control, which owns RTS.
    Reset {
        /// Reset into download mode, for flashing (esptool's sequence for
        /// boards with a USB-UART chip).
        #[arg(long, group = "how")]
        esp32: bool,
        /// Reset and run the application. Also gets the chip out of download
        /// mode after flashing.
        #[arg(long, group = "how")]
        esp32_run: bool,
        /// Like `--esp32`, for the chip's built-in USB-Serial/JTAG port
        /// (ESP32-C3, S3, C6, …).
        #[arg(long, group = "how")]
        esp32_usb: bool,
        /// Custom sequence: space/comma-separated steps `dtr=0|1`, `rts=0|1`,
        /// `dtr=0|1+rts=0|1`, `wait=<ms>`, executed in order on the real port.
        #[arg(long, group = "how")]
        seq: Option<String>,
    },

    // ──────── Virtual port (client-side) ────────
    /// Create an on-demand virtual serial port on THIS machine, bridged to
    /// the device through the daemon.
    ///
    /// `openpty()`s a fresh master/slave pair here — this also works against
    /// a remote daemon over `-s tcp://...` — and publishes the slave under a
    /// symlink: default `/tmp/tether-<id>-<n>.pty`, or `--link PATH`. Point
    /// any serial tool (minicom, screen, pyserial, a vendor flasher) at that
    /// path; it behaves like a real device node while `tether` relays bytes
    /// to/from the daemon underneath. Distinct from the daemon's own `pty=`
    /// device option (see `tetherd --help`) — this one lives in the client
    /// and needs no daemon reconfiguration. With the global `--json`,
    /// readiness is a single NDJSON line instead of the bare link path.
    ///
    /// Baud rate set by the attached tool is a no-op: a PTY has no UART, so
    /// the real transfer rate is whatever the daemon's device config says.
    /// For flashing: pass `--lock` to hold the writer lock for the session,
    /// and run `tether reset` first if the flasher needs DTR/RTS auto-reset
    /// (a PTY can't carry modem control).
    ///
    /// One tool per virtual port — run a separate `tether pty` (its own
    /// `--link`) for each concurrent tool.
    Pty {
        /// Publish the slave under this path instead of the default
        /// `/tmp/tether-<id>-<n>.pty`.
        #[arg(long, value_name = "PATH")]
        link: Option<String>,
        /// Attach read-only: bytes typed into the virtual port are counted
        /// and dropped instead of reaching the device.
        #[arg(long)]
        read_only: bool,
        /// Hold the device's writer lock for this session (see `tether run
        /// --preempt`). Needs a `tetherd` new enough to know the `lock` RPC.
        #[arg(long)]
        lock: bool,
        /// Spawn CMD once the port is ready; every `{}` in its arguments is
        /// replaced by the link path (appended as a final argument if none
        /// contains `{}`). Bridging continues while CMD runs; `tether pty`
        /// exits with CMD's status when it exits.
        #[arg(last = true)]
        exec: Vec<String>,
    },

    // ──────── Lifecycle ────────
    /// Drop and reopen the serial device (kick a wedged bus).
    ///
    /// The daemon closes the open port and immediately tries to reopen.
    /// Useful when `status` shows `connected:true` but commands hang —
    /// usually a USB driver hiccup or a half-completed board reset.
    Reconnect {
        /// Don't wait for the device to come back online.
        #[arg(long)]
        nowait: bool,
        /// How long to wait for the device to reopen.
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u32,
    },
    /// Explicitly close the port; auto-reconnect pauses until `connect`.
    ///
    /// Use this to hand the device temporarily to another tool (`flashrom`,
    /// vendor flasher, etc.) without killing the daemon. The daemon
    /// remembers the explicit-disconnect state and won't auto-reopen.
    Disconnect,
    /// Reopen a port closed by `tether disconnect`.
    ///
    /// No-op if the device wasn't explicitly disconnected. Returns the
    /// fresh device info; pair with `--json` to see the new `connected`
    /// flag.
    Connect,
}

/// Tio-like quick-start sugar: if the user runs `tether /dev/ttyUSB0`
/// (path as the first positional arg, no daemon involvement), rewrite the
/// argv to `tether -D /dev/ttyUSB0` so the existing standalone-mode code
/// path takes over. The goal is for a first-time user to never have to
/// know about the daemon/client split.
///
/// Detection rule (intentionally narrow to avoid surprising existing
/// users):
///   - We look at `args[1]` only. If a user mixes leading flags with a
///     path positional later, they should still pass `-D` explicitly.
///   - The token must contain `/` or start with `~` to count as a path.
///     Plain identifiers (`status`, `dtr`, `board0`, …) fall through to
///     normal subcommand parsing.
pub fn rewrite_argv_for_path_shorthand(args: &mut Vec<String>) {
    if args.len() < 2 {
        return;
    }
    let first = &args[1];
    if first.starts_with('-') {
        return; // user gave a flag first; don't second-guess
    }
    let looks_like_path = first.contains('/') || first.starts_with('~');
    if !looks_like_path {
        return;
    }
    // Don't double-up if the user somehow already passed `-D` later.
    if args.iter().skip(2).any(|a| a == "-D" || a == "--device") {
        return;
    }
    args.insert(1, "-D".to_string());
}

/// Commands for scripts and agents: never stop to ask which device.
pub fn is_scripted(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::Exec { .. } | Cmd::Run { .. } | Cmd::Send { .. } | Cmd::Expect { .. } | Cmd::Log { .. }
    )
}

/// Commands whose stdout is a stream, not one result.
pub fn is_stream(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Shell { .. } | Cmd::Tail { .. } | Cmd::Pty { .. })
}

/// The subcommand's name, for the session list in `status`.
pub fn command_name(cmd: &Cmd) -> &'static str {
    match cmd {
        Cmd::Shell { .. } => "shell",
        Cmd::Tail { .. } => "tail",
        Cmd::Log { .. } => "log",
        Cmd::Sync { .. } => "sync",
        Cmd::Send { .. } => "send",
        Cmd::Expect { .. } => "expect",
        Cmd::Run { .. } => "run",
        Cmd::Exec { .. } => "exec",
        _ => "client",
    }
}

/// False for commands that don't target a specific device (so the multi-device
/// picker shouldn't fire for them).
pub fn command_needs_device(cmd: &Cmd) -> bool {
    !matches!(cmd, Cmd::Status | Cmd::ListDevices | Cmd::Ports | Cmd::Agents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_needs_device_excludes_inspection_commands() {
        assert!(!command_needs_device(&Cmd::Status));
        assert!(!command_needs_device(&Cmd::ListDevices));
        assert!(!command_needs_device(&Cmd::Ports));
        assert!(!command_needs_device(&Cmd::Agents));
        assert!(command_needs_device(&Cmd::Tail { from: "now".into() }));
        assert!(command_needs_device(&Cmd::Lines));
    }

    #[test]
    fn help_lists_every_subcommand() {
        use clap::CommandFactory;
        let list = HELP_TEMPLATE.split("Options:").next().unwrap();
        let words: Vec<&str> = list.split([' ', ',', '\n']).collect();
        for c in Cli::command().get_subcommands() {
            assert!(words.contains(&c.get_name()), "`{}` is missing from --help", c.get_name());
        }
    }

    #[test]
    fn published_agent_guide_matches_the_built_in_one() {
        // Absent when the crate is built on its own, outside the repository.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/AGENT_USAGE.md");
        if let Ok(doc) = std::fs::read_to_string(path) {
            assert!(doc == AGENTS_GUIDE, "copy src/bin/tether/agent_guide.md to docs/AGENT_USAGE.md");
        }
    }
}
