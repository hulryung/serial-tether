//! Command-line surface: flags, subcommands, help text.

use clap::{Parser, Subcommand};

/// Trailing footer for `tether --help`. Kept brief so the long-help output
/// still fits a single screen on most terminals; the URLs let humans (and
/// AI agents) follow up to the canonical docs without leaving the CLI.
pub const HELP_FOOTER: &str = "\
EXAMPLES:
    tether /dev/ttyUSB0                            tio-style standalone shell
    tether status                                  show daemon + device info
    tether run \"version\" -u \"# \" --literal         atomic scripted RPC
    tether -d board0 lines                         multi-device line control
    tether -d board0 config --baud 9600            live serial config change

COMMANDS BY CATEGORY:
    Interactive:    shell, tail, sync
    Scripted RPCs:  send, expect, run, exec
    Inspection:     status, list-devices, ports, config, agents
    Line control:   break, dtr, rts, lines
    Virtual port:   pty
    Lifecycle:      reconnect, disconnect, connect

LEARN MORE:
    Agents: run `tether agents` for a ready-to-use cookbook (no daemon needed).
    AI-agent setup (paste-and-go AGENTS.md / CLAUDE.md block):
        https://github.com/hulryung/serial-tether/blob/main/docs/AI_AGENT_GUIDE.md
    Cookbook the agent itself reads (canonical command + pitfalls):
        https://github.com/hulryung/serial-tether/blob/main/docs/AGENT_USAGE.md
    Wire protocol spec (JSON-RPC 2.0 / NDJSON, error codes, stability):
        https://github.com/hulryung/serial-tether/blob/main/docs/PROTOCOL.md
    Source / issues:
        https://github.com/hulryung/serial-tether
";

/// Self-contained agent cookbook printed by `tether agents`. Kept current with
/// the CLI so an agent can learn the tool from one local command, no network.
pub const AGENTS_GUIDE: &str = r#"# Using `tether` (serial console for agents)

`tether` talks to a serial device through the `tetherd` daemon. The daemon owns
the port; you attach as a client. You don't start or manage the daemon.

## Rules — read first
- ALWAYS target a device explicitly with `-d <id>`. Multi-device daemons require
  it; without it you get an `AmbiguousDevice` error (or, on a TTY, a menu).
- Export `TETHER_NONINTERACTIVE=1` so tether never blocks on a prompt, even if
  your harness allocates a PTY. (Same as the `--no-interactive` flag.)
- Prefer `exec` for shell commands: it returns just the output and the device's
  own exit status.

## Discover what's connected
    tether list-devices --json      # ids, paths, connected state
    tether status --json            # daemon + default device

## Run a command and capture only its output (device at a shell prompt)
    tether -d <id> exec "<cmd>"          # stdout = output; exit = device status
    tether -d <id> exec "<cmd>" --json   # {output, exit_code, duration_ms}
    # exits with the device command's status, like ssh:
    if tether -d <id> exec "test -f /etc/os-release"; then echo yes; fi
    # exec works on Linux shells (bash/busybox/dash) AND hush-enabled U-Boot.
    # It defaults to --newline cr, so U-Boot works out of the box; if a device
    # is registered shell=uboot the CR-only rule is enforced automatically.

## U-Boot / bootloader consoles
    # Easiest: register the device with shell=uboot (daemon or -D config):
    #   tetherd -D board=/dev/ttyUSB0,shell=uboot,prompt='=> '
    # then plain exec/run just work:
    tether -d board exec "mdio list"
    tether -d board run "printenv"          # -u defaults to the device prompt=
    # NEVER send crlf to U-Boot: CR runs the line, the trailing LF repeats it
    # (double execution). Use cr. exec on a shell=uboot device forces cr for you.
    # A U-Boot built WITHOUT the hush parser can't run exec at all — use run:
    tether -d board run "<cmd>" -u "=> " --newline cr

## NuttX (NSH) consoles
    # Register the device with shell=nsh, or exec times out: NSH's line limit
    # (64-80 chars) is too short for the default wrapper.
    #   tetherd -D board=/dev/ttyACM0,shell=nsh     # prompt='nsh> ', newline=cr
    tether -d board exec "uname -a"         # NSH reports status as 0 or 1 only

## Raw / non-shell console (no shell at all)
    tether -d <id> run "<cmd>" -u "<prompt-regex>" --newline cr --json
    tether -d <id> send "<bytes>" --newline cr
    tether -d <id> expect "<pattern>" --timeout-ms 5000

## Observe live output
    tether -d <id> tail                 # follow, like tail -f (Ctrl-C to stop)
    tether -d <id> tail --from start    # replay what's buffered, then follow

## Exit codes
    0 ok   2 protocol   3 connection   4 disconnected   5 buffer-overflow
    6 lock-contention   7 unauthorized   8 exec-ran-but-no-numeric-status
    124 timeout
    (exec additionally passes through the device command's own exit status;
     exit 8 / exit_code:null means the command ran but the shell isn't POSIX —
     see docs/EXEC_NONPOSIX_SHELLS.md)

## Remote daemon (over TCP)
    export TETHER_AUTH_TOKEN=<token>
    tether -s tcp://<host>:5557 -d <id> exec "<cmd>"

## Hand the port to a non-tether tool (virtual serial port)
    tether -d <id> pty -- <tool> {}          # private virtual port; {} = its path (also $TETHER_PTY);
                                             # port lives exactly as long as <tool>; exit code passes through
    tether -d <id> pty --link /tmp/my.pty    # or: print the path on stdout (flushed, after ready), run until killed
    tether -d <id> pty --read-only           # observation-only port
    tether -d <id> pty --lock -- <flasher> {}   # exclusive: other sessions' writes fail with lock_contention
Rules: one tool per virtual port (simultaneous readers split the byte stream);
baud set by the tool on the virtual port is a no-op (real rate = daemon config);
DTR/RTS can't traverse a PTY — reset the board first with
`tether -d <id> reset --esp32`, and restart it afterwards with `--esp32-run`.

## Pitfalls
- No `-d` on a multi-device daemon → error. Always pass `-d <id>`.
- Don't pass a raw /dev path in scripts (`tether /dev/...`): it spawns or
  redirects a daemon. Use `-d <id>` against the shared daemon instead.
- `exec` needs a shell (Linux shell or hush-enabled U-Boot). For a truly raw
  console (`shell=none`) exec refuses immediately — use run/send/expect.
- NEVER `--newline crlf` toward U-Boot — it double-executes every command.
  Use `cr` (or register the device `shell=uboot`, which enforces it).
- `run` exits 0 whenever its pattern matched, even if the command failed or
  doesn't exist. Use `exec` to get the command's status.
- `--timeout-ms` starts when the command is sent. Waiting for another client's
  `run`/`exec`/`lock` to finish comes on top (`--preempt fail` = don't wait).
- exit_code null (JSON) / exit 8: the command ran but the shell reported no
  numeric status — usually a non-POSIX console. See docs/EXEC_NONPOSIX_SHELLS.md.
- `output` (in --json) is decoded UTF-8 with ANSI/echo stripped — use it, not `before`.
"#;

#[derive(Parser, Debug)]
#[command(
    name = "tether",
    version,
    about = "tether — share any serial port with humans, scripts, and AI agents",
    long_about = "tether — share any serial port with humans, scripts, and AI agents.\n\n\
                  Most people never need to think about the daemon/client split:\n  \
                  tether /dev/ttyUSB0          tio-style — auto-spawn private daemon, drop to shell\n  \
                  tether                       attach to /tmp/tetherd.sock (long-lived daemon)\n  \
                  tether status                inspect daemon + device(s)\n\n\
                  Pass <PATH> as the first arg (or `-D <PATH>`) to run in standalone mode\n\
                  for a single throwaway session.",
    after_long_help = HELP_FOOTER
)]
pub struct Cli {
    /// Daemon endpoint. Either a UDS path (e.g. /tmp/tetherd.sock) or
    /// `tcp://host:port` / `tcp:host:port` for a remote daemon.
    ///
    /// Default: `/tmp/tetherd.sock`, or `/tmp/tetherd-<NAME>.sock` if
    /// `--name` is set.
    #[arg(short = 's', long, global = true, conflicts_with = "name", help_heading = "Endpoint")]
    pub socket: Option<String>,

    /// Connect to the named daemon at `/tmp/tetherd-<NAME>.sock`.
    ///
    /// Convenience alias when `tetherd` was started with the same `--name`.
    /// Mutually exclusive with `--socket` (use `-s tcp://...` for TCP).
    #[arg(long, global = true, value_name = "NAME", help_heading = "Endpoint")]
    pub name: Option<String>,

    /// Target device id within the daemon. Required when the daemon serves
    /// more than one device (otherwise the daemon answers `AmbiguousDevice`).
    /// Single-device daemons may omit this — it falls through to the only
    /// device. Distinct from `--name` (which selects which *daemon*).
    #[arg(short = 'd', long, global = true, value_name = "ID", help_heading = "Device target")]
    pub device_id: Option<String>,

    /// Emit raw JSON output instead of human-readable form.
    #[arg(long, global = true, help_heading = "Output")]
    pub json: bool,

    /// Auto-reconnect + retry once on a `device_disconnected` reply.
    ///
    /// Useful for long-running scripts that should ride out a USB
    /// hiccup. Off by default.
    #[arg(long, global = true, help_heading = "Output")]
    pub auto_reconnect: bool,

    /// Never prompt: disable the interactive port / device pickers and fail
    /// with the usual error instead. For agents and automation that may run
    /// under a PTY. Setting `TETHER_NONINTERACTIVE=1` does the same.
    #[arg(long, global = true, help_heading = "Output")]
    pub no_interactive: bool,

    /// Auth token for TCP transport (alternative to TETHER_AUTH_TOKEN env var).
    #[arg(long, global = true, env = "TETHER_AUTH_TOKEN", help_heading = "TCP auth")]
    pub auth_token: Option<String>,

    /// Standalone mode: also start a private `tetherd` for this device,
    /// run the requested command (or shell), then shut the daemon down
    /// when the client exits. Same UX as `tio /dev/ttyUSB0`.
    /// Cannot be combined with `-s tcp://...` or an explicit `-s` socket.
    ///
    /// Accepts the same inline settings as `tetherd -D`, including console
    /// personality: `-D /dev/ttyUSB0,shell=uboot,prompt='=> '` makes `exec`
    /// use CR-only framing and `run`'s `-u` default to the prompt.
    #[arg(short = 'D', long, global = true, value_name = "DEVICE", help_heading = "Standalone mode")]
    pub device: Option<String>,

    /// Baud rate for standalone mode (only used when `-D` is given).
    /// Not `global` so the `config` subcommand can have its own optional
    /// `--baud` flag for `set_device`.
    #[arg(short = 'b', long, default_value_t = 115200, help_heading = "Standalone mode")]
    pub baud: u32,

    /// Also expose the embedded daemon over TCP while you're in standalone mode.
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
        /// Optional when the target device has a `prompt=` configured (see
        /// `-D`/daemon device config): that prompt regex is used as the
        /// default. Without either, `run` errors asking for `-u`.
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
        /// Most embedded shells (U-Boot, busybox, Linux login) want `crlf`,
        /// `lf`, or (U-Boot) `cr`. Defaults to the device's configured
        /// `newline=`, else `none`. Never use `crlf` toward U-Boot — its CLI
        /// double-executes (CR runs the line, the trailing LF repeats it).
        #[arg(long, value_parser = ["none", "lf", "cr", "crlf"])]
        newline: Option<String>,
    },
    /// Run a shell command on the device and capture just its output.
    ///
    /// Wraps `<data>` so the device shell brackets the output with unique
    /// markers and reports the command's exit status, then returns only the
    /// bytes the command produced — no prompt-parsing or BEGIN/END scaffolding
    /// on your side, and the echoed command line is dropped even when the
    /// device terminal wraps it. The captured output goes to stdout; `tether
    /// exec` then exits with the *device command's* status, like `ssh`. Pair
    /// with `--json` to get `{output, exit_code, duration_ms}`.
    ///
    /// Assumes a POSIX-ish shell on the device (busybox, dash, bash, U-Boot
    /// hush) sitting at a prompt. For NuttX, register the device `shell=nsh`. Not for raw/non-shell consoles — use
    /// `send` + `expect` / `run` there.
    Exec {
        /// The command line to run on the device shell.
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

/// Commands that don't target a specific device (so the multi-device picker
/// shouldn't fire for them).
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
}
