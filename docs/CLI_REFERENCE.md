# CLI Reference

Complete flag-by-flag reference for `tether` (client) and `tetherd` (daemon).
`tether <command> --help` has the same information.

New to the tool? Start with [docs/GETTING_STARTED.md](GETTING_STARTED.md) or
the top-level [README.md](../README.md). Task-oriented walkthroughs (flashing
through a shared port, CI with a virtual serial port, multi-board setups) live
in [docs/COOKBOOK.md](COOKBOOK.md). This page is the reference, not the tour.

## Synopsis

```
tether [OPTIONS] [COMMAND]
tether <PATH> [COMMAND]            # bare-path shorthand — see "Standalone mode" below
tetherd --device <[ID=]PATH[,KEY=VAL...]> [OPTIONS]
```

`tether` with no command drops into the interactive `shell`. Every subcommand
accepts the same global flags (endpoint, device target, output, TCP auth,
standalone mode) in addition to its own; they're documented once here instead
of repeated per command.

### Endpoint resolution order

1. `-s, --socket <SOCKET>` if given — a UDS path (`/tmp/tetherd.sock`) or
   `tcp://host:port` / `tcp:host:port` for a remote daemon.
2. `--name <NAME>` if given — shorthand for `-s /tmp/tetherd-<NAME>.sock`.
   Mutually exclusive with `--socket` (for TCP, pass `-s tcp://...` directly).
3. `TETHER_SOCKET`, if set: same values as `--socket`.
4. Default: `/tmp/tetherd.sock`.
5. If nothing listens there: the only other daemon you run on this machine,
   including the private one behind an open `tether /dev/ttyUSB0`. With `-d <id>`
   it is the one that has that device. If several fit, `tether` lists them and
   asks for `-s`. A line on stderr says which one it joined.

### Bare-path shorthand

```sh
tether /dev/ttyUSB0 [COMMAND...]
```

is rewritten to `tether -D /dev/ttyUSB0 [COMMAND...]` before parsing (the
client detects a first argument that isn't a known subcommand and looks like a
device path). It brings up a private `tetherd`, runs the command (or drops
into `shell` if none was given), and tears the daemon down on exit — the same
UX as `tio /dev/ttyUSB0`. If a daemon is already managing that exact path, it
attaches to it as a client instead of spawning a second one (a notice prints
to stderr) — safe to script without checking `pgrep tetherd` first.

## Global flags

| Flag | Default | Meaning |
|---|---|---|
| `-s, --socket <SOCKET>` | see above | Daemon endpoint: UDS path or `tcp://host:port`. Same as `TETHER_SOCKET`. |
| `--name <NAME>` | — | Connect to `/tmp/tetherd-<NAME>.sock`. Conflicts with `--socket`. |
| `-d, --device-id <ID>` | — | Device to target. Required on multi-device daemons (else `-32015 ambiguous_device`); optional on single-device daemons. Same as `TETHER_DEVICE`. |
| `--json` | `false` | Print JSON instead of text, never prompt. If tether itself fails, the JSON has an `error` field — see [Exit codes](#exit-codes). |
| `--auto-reconnect` | `false` | Auto-reconnect + retry once on a `device_disconnected` reply. |
| `--no-interactive` | `false` | Never show an interactive port/device picker; fail with the normal error instead. `exec`, `run`, `send`, `expect`, `log` and anything with `--json` never prompt anyway. Same as `TETHER_NONINTERACTIVE=1`. |
| `--auth-token <TOKEN>` | — | Auth token for TCP transport. Same as `TETHER_AUTH_TOKEN` env var. |
| `-D, --device <DEVICE>` | — | Standalone mode: spawn a private `tetherd` for this device (accepts the same `[ID=]PATH[,KEY=VAL...]` spec as `tetherd -D`). Mutually exclusive with `-s tcp://...` / explicit `-s`. |
| `-b, --baud <BAUD>` | `115200` | Baud for standalone mode (`-D`) only. |
| `--tcp[=<HOST:PORT>]` | off | Standalone mode only: also expose the embedded daemon over TCP. Bare `--tcp` binds `0.0.0.0:5557`; use `--tcp=HOST:PORT` for a custom bind (the `=` is required so a following subcommand name isn't parsed as the value). Auto-generates and prints an auth token if `--auth-token` isn't given. Dies when you quit the standalone session. |

`-h`/`--help` and `-V`/`--version` are also global (clap-provided).

## Commands

### Interactive

#### `shell`

Raw-mode interactive terminal. Forwards stdin to the device; renders device
output on stdout. Default when no subcommand is given.

```
tether shell [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `--from <FROM>` | `now` | Replay position on attach: `start` \| `now`. |

Escape prefix is Ctrl-A: `Q` quit, `C` show config, `V` list ports, `B`
BREAK, `D` toggle DTR, `R` toggle RTS, `L` modem status, `?` help, Ctrl-A
again sends a literal Ctrl-A to the device.

```sh
tether shell                    # attach to the default daemon
tether shell --from start       # replay the buffer before following live
```

#### `tail`

Stream live device output to stdout, like `tail -f`. Read-only — doesn't take
the writer lock, so it runs alongside `send`/`exec`/`shell`/other `tail`s.
Device bytes go to stdout; connect/disconnect notices go to stderr.

```
tether tail [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `--from <FROM>` | `now` | `now` = only new output; `start` = replay the buffer first, then follow. |

```sh
tether -d board0 tail > console.log &     # background logger
tether -d board0 tail --from start        # see what's already buffered
```

#### `log`

Print what the device has output so far, and exit. Reads the daemon's buffer
(64 KiB unless `tetherd --buffer-capacity` says otherwise), so it includes what
came before you looked: a boot log, a crash. Sends nothing to the device.

```
tether log [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `-n, --lines <N>` | `100`, or all with `--from-seq` | Only the last N lines. |
| `--from-seq <SEQ>` | — | Only output after this position: `end_seq` of an earlier `--json` result, or `sent_at_seq` from `send`. |
| `--max-output-bytes <N>` | `65536` | Print at most this much; older output is dropped first. |

```sh
tether log                      # the last 100 lines
tether --json log -n 20         # with end_seq, to continue from later
```

**From the log file.** The daemon also writes everything to a file (see
[`tetherd`](#log-file)). Any of these flags reads that instead of the buffer, so it
goes back further than the buffer and past a restart:

| Flag | Meaning |
|---|---|
| `--since <TIME>` | From this time on: `30m`, `8h`, `2d` (ago), `03:00` (the last time it was that), `"2027-01-03 03:00"`, `2027-01-03`, or RFC 3339. |
| `--until <TIME>` | Up to this time. |
| `--grep <REGEX>` | Only matching lines. `(?i)` ignores case. The sender counts as part of the line. |
| `--history` | The log file without a filter. |

`-n` defaults to 100 with `--history` or `--until` alone, and to no limit with
`--since` or `--grep`. If more matches than `--max-output-bytes` (here at most
393216), the newest are printed and a line on stderr says so.

If no daemon is running on this machine, `tether` reads the files itself, from
the default directory or `TETHER_LOG_DIR`.

```sh
tether log --since 8h --grep '(?i)panic|error'
tether log --since 03:10 --until 03:15
```

With `--json`: `{entries: [{time, kind, text, from}], truncated, log_dir}`, where
`kind` is `output`, `input` or `event`, and `from` is only there for `input`.

#### `sync`

Send CR and wait until the device goes idle; print the last line as a prompt
candidate. Useful for detecting an unknown prompt before a `run` sequence —
see [docs/COOKBOOK.md](COOKBOOK.md) for the full pattern.

```
tether sync [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `--idle-ms <MS>` | `300` | Treat the device as idle once this many ms pass with no new output. |
| `--timeout-ms <MS>` | `2000` | Give up if the device never goes idle. |

```sh
PROMPT=$(tether -d board0 sync --idle-ms 500 --timeout-ms 3000)
```

### Scripted RPCs

#### `send`

Send data to the device. Fire-and-forget — does not wait for a response and
does not take the writer lock (bytes may interleave with other clients'
writes).

```
tether send [OPTIONS] <DATA>
```

| Arg/Flag | Default | Meaning |
|---|---|---|
| `<DATA>` | — | Bytes to send. |
| `--base64` | off | Treat `<DATA>` as base64. |
| `--newline <NL>` | `none` | Append a terminator: `none` \| `lf` \| `cr` \| `crlf`. |

```sh
tether -d board0 send "version" --newline crlf
```

#### `expect`

Wait until a pattern appears in the device output.

```
tether expect [OPTIONS] <PATTERN>
```

| Arg/Flag | Default | Meaning |
|---|---|---|
| `<PATTERN>` | — | Pattern to wait for (regex unless `--literal`). |
| `--timeout-ms <MS>` | `3000` | Give up after this long. |
| `--literal` | off | Match `<PATTERN>` as a fixed string, not a regex. |
| `--strip-ansi <BOOL>` | `true` | Strip ANSI escapes before matching. |
| `--max-output-bytes <N>` | `8192` | Cap captured pre-match output to the trailing N bytes. |
| `--from-seq <SEQ>` | now | Search from this position. Pass the `sent_at_seq` that `send` printed, or a reply that arrives before `expect` starts is missed. |

```sh
tether -d board0 expect "# $" --timeout-ms 3000

seq=$(tether --json send "reboot" --newline cr | jq .sent_at_seq)
tether expect "login: " --from-seq "$seq" --timeout-ms 60000
```

Prefer `run` when nothing has to happen in between: it also keeps other clients
from writing until the match.

#### `run`

Atomic send + expect, executed on the server (holds the writer lock for the
transaction — race-free even with other clients attached).

```
tether run [OPTIONS] <DATA>
```

| Arg/Flag | Default | Meaning |
|---|---|---|
| `<DATA>` | — | Data/command to send before waiting for `--until`. |
| `-u, --until <PATTERN>` | device `prompt=`, else the prompt the console is sitting at | Pattern that ends the wait (regex unless `--literal`). |
| `--timeout-ms <MS>` | `3000` | Give up waiting for `--until`. Counted from when the command is sent; time queued behind another client's `run`/`exec`/`lock` comes on top (`--preempt fail` = don't queue). |
| `--literal` | off | Match `--until` as a literal string. |
| `--strip-ansi <BOOL>` | `true` | Strip ANSI escapes before matching. |
| `--strip-echo <BOOL>` | `true` | Strip the echoed command line from the response. |
| `--max-output-bytes <N>` | `8192` | Cap captured output to the trailing N bytes. |
| `--preempt <MODE>` | `queue` | Writer-lock contention behavior: `queue` \| `fail` \| `force`. |
| `--newline <NL>` | device `newline=`, else `cr` without `-u` and `none` with it | Terminator to append: `none` \| `lf` \| `cr` \| `crlf`. **Never `crlf` toward U-Boot** — double-executes. |

Without `-u`, `run` sends the command and waits for the prompt to come back. If
the console isn't at a recognisable prompt, it fails at once and says what to
pass. With `-u`, nothing is appended to your data unless you ask for it with
`--newline`.

`run` exits 0 as soon as the pattern matches. It does not know the command's
own status, so an unknown or failing command still exits 0 — use `exec` for
that.

```sh
tether run "version"                                             # wait for the prompt
tether run "boot" --newline cr -u "login: " --timeout-ms 60000   # wait for something else
```

#### `exec`

Run a command on the device: prints its output, exits with its status, like
`ssh host cmd`. The echoed command and the prompt are not part of the output.

How it frames the command depends on the console, which the daemon recognises
from the device's output, unless `shell=` / `prompt=` is set:

| Console | How | Status |
|---|---|---|
| Linux, busybox, U-Boot with hush | begin and end markers around the command | the command's own |
| NuttX (`nsh> `) | the command, then a short status line | 0 or 1, all NSH reports |
| only a prompt (ESP-IDF, Zephyr, monitors) | the command, then wait for the same prompt | none: exit 8, `exit_code: null` |

A device set to `shell=none` without `prompt=` is refused immediately.

```
tether exec [OPTIONS] <DATA>
```

| Arg/Flag | Default | Meaning |
|---|---|---|
| `<DATA>` | — | Command line to run on the device shell. |
| `--timeout-ms <MS>` | `5000` | Give up if the command hasn't finished. Counted from when the command is sent; time queued behind another client's `run`/`exec`/`lock` comes on top (`--preempt fail` = don't queue). |
| `--strip-ansi <BOOL>` | `true` | Strip ANSI escapes from captured output. |
| `--max-output-bytes <N>` | `65536` | Cap captured output to the trailing N bytes. |
| `--preempt <MODE>` | `queue` | Writer-lock contention behavior: `queue` \| `fail` \| `force`. |
| `--newline <NL>` | device `newline=`, else `cr` | Terminator used to submit the command: `lf` \| `cr` \| `crlf` (no `none` — unlike `send`/`run`). A `shell=uboot` device always forces `cr` regardless of this flag. |

```sh
tether -d board0 exec "uname -a"
tether -d board0 exec "cat /proc/uptime" --json     # {output, exit_code, duration_ms, truncated}
if tether -d board0 exec "test -f /etc/os-release"; then echo present; fi
```

After a timeout the output so far is still printed, and the command may still be
running on the device: look with `tether log`, stop it with
`tether send $'\x03'`. Background: [EXEC_NONPOSIX_SHELLS.md](EXEC_NONPOSIX_SHELLS.md).

### Inspection

#### `status`

Show the device, its settings, what kind of console it looks like, and who is
connected. The text is for people and may change; scripts should use `--json`,
which also has the buffer positions and the lock holder.

```
tether status [OPTIONS]
```

No subcommand-specific flags.

```sh
tether status
tether --json status | jq '{path: .device.path, baud: .device.baud}'
```

With `-d`/`--device-id`, the top-level `device`/`buffer`/`lock`/`sessions`
fields describe **that** device (an unknown id errors, listing the ids the
daemon does have). Without `-d`, they describe the daemon's default device
(the first `-D` given, or the only device). The `devices` array always
carries every device either way:

```sh
tether -d board1 --json status | jq '{path: .device.path, baud: .device.baud}'
tether --json status | jq '.devices[] | select(.id == "board0")'
```

#### `list-devices`

List every device the daemon manages: id, path, serial settings, connected
state, console personality (`shell`/`prompt`/`newline` as configured,
`detected_shell`/`detected_prompt` as seen in the output), and which id is the
default (used when `-d` is omitted on a single-device daemon).

```
tether list-devices [OPTIONS]
```

No subcommand-specific flags. Daemon-wide — `-d` is accepted but ignored.

```sh
tether --json list-devices
```

#### `ports`

List serial ports the daemon's host machine knows about (for picking a
device path). Returns an empty `ports` array on platforms/containers that
can't enumerate.

```
tether ports [OPTIONS]
```

No subcommand-specific flags.

```sh
tether --json ports
```

#### `config`

Show or change the live serial configuration. With no flags, prints current
settings. With one or more of the flags below, applies a partial update
(`set_device`) and prints the new state — the port stays open, in-flight
reads/writes aren't interrupted.

```
tether config [OPTIONS]
```

| Flag | Values | Meaning |
|---|---|---|
| `--baud <N>` | e.g. `9600`, `115200`, `921600` | New baud rate. |
| `--data-bits <N>` | `5`\|`6`\|`7`\|`8` | Data bits. |
| `--parity <P>` | `none`\|`odd`\|`even` | Parity. |
| `--stop-bits <N>` | `1`\|`2` | Stop bits. |
| `--flow <F>` | `none`\|`software`\|`hardware` | Flow control. |

```sh
tether -d board0 config                    # show
tether -d board0 config --baud 921600      # change live
```

A PTY-backed device (`pty=` on the daemon, or the client's own `tether pty`)
can't accept these — returns `-32007 unsupported_serial_op`.

#### `agents`

Print the one-page [guide for AI agents](AGENT_USAGE.md) and exit; no daemon
needed.

```
tether agents [OPTIONS]
```

No subcommand-specific flags.

### Line control

Hardware-only — a PTY/pipe-backed device returns `-32007
unsupported_serial_op` for all four.

#### `break`

Send a serial BREAK pulse.

```
tether break [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `--duration-ms <MS>` | `250` | Break duration (matches `tio`'s default). |

#### `dtr`

Drive the DTR (Data Terminal Ready) output line.

```
tether dtr [OPTIONS] <STATE>
```

| Arg | Values | Meaning |
|---|---|---|
| `<STATE>` | `on`\|`off` | Assert / deassert. |

#### `rts`

Drive the RTS (Request To Send) output line. Same shape as `dtr`. Fails under
`flow=hardware`, where the driver owns RTS.

```
tether rts [OPTIONS] <STATE>
```

| Arg | Values | Meaning |
|---|---|---|
| `<STATE>` | `on`\|`off` | Assert / deassert. |

#### `lines`

Read the modem status lines: the inputs, and DTR/RTS as currently driven.

```
tether lines [OPTIONS]
```

No subcommand-specific flags. Human output looks like `CTS=1 DSR=0 RI=0
DCD=1 DTR=1 RTS=1`; `--json` gives `{"cts":true,"dsr":false,"ri":false,
"dcd":true,"dtr":true,"rts":true}`. A note on stderr says when DTR/RTS would
keep an ESP32-style board in reset or send it to download mode.

### Virtual port

#### `pty`

Create an on-demand virtual serial port on **this** machine, bridged to the
device through the daemon (works over `-s tcp://...` too — a board on a lab
host becomes a local port on your laptop). Any serial tool (minicom, screen,
pyserial, a vendor flasher) can open the published path like a real device
node. Distinct from the daemon's own always-on `pty=` device option (see
`tetherd -D` below) — this one is client-side and needs no daemon
reconfiguration.

```
tether pty [OPTIONS] [-- <EXEC>...]
```

| Arg/Flag | Default | Meaning |
|---|---|---|
| `[EXEC]...` | — | Spawn this command once the port is ready; `{}` in its args is replaced with the link path (appended as a final arg if no `{}` appears). Bridging continues while it runs; `tether pty` exits with its status. |
| `--link <PATH>` | `/tmp/tether-<id>-<n>.pty` | Publish the slave under this path instead. |
| `--read-only` | off | Bytes typed into the virtual port are counted and dropped instead of reaching the device. |
| `--lock` | off | Hold the device's exclusive writer lock for the session (needs a `tetherd` new enough to know the `lock` RPC). |

Baud set by the attached tool is a no-op — a PTY has no UART; the real rate
is the daemon's device config. Run one `tether pty` per concurrent tool
(never point two tools at the same virtual port — the kernel splits the byte
stream between simultaneous readers). See [COOKBOOK.md](COOKBOOK.md) for the
full flashing recipe (`reset` + `pty --lock`).

```sh
tether -d board0 pty -- minicom -D {}
tether -d board0 pty --link /tmp/board0.pty
tether -d board0 pty --lock -- esptool --port {} --before no_reset --after no_reset write_flash ...
```

### Lifecycle

#### `reset`

Reset the board by driving a DTR/RTS sequence on the **real** port (not a
PTY — a virtual port carries no modem control, so this is how you reset a
board that's currently shared through `pty=`).

```
tether reset [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `--esp32-run` | — | Reset and run the application. Use it to reboot a board, and after flashing. |
| `--esp32` | — | Reset into download mode, for flashing (esptool's sequence for boards with a USB-UART chip). |
| `--esp32-usb` | — | Same, for the chip's built-in USB-Serial/JTAG port (ESP32-C3, S3, C6, …). |
| `--seq <SEQ>` | — | Custom sequence: space/comma-separated `dtr=0\|1`, `rts=0\|1`, `wait=<ms>` steps, executed in order. `dtr=0\|1+rts=0\|1` changes both at the same instant. |

Exactly one of these is required. The daemon runs the sequence in one piece
(60 s of waits at most), so its timing doesn't depend on the connection. Fails
under `flow=hardware` if the sequence sets RTS.

```sh
tether -d esp32 reset --esp32-run
tether -d esp32 reset --seq "dtr=0+rts=1 wait=100 dtr=0+rts=0"
```

#### `reconnect`

Drop and reopen the serial device — for a wedged bus (`status` shows
`connected:true` but commands hang; usually a USB driver hiccup or a
half-completed board reset).

```
tether reconnect [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `--nowait` | off | Don't wait for the device to come back online. |
| `--timeout-ms <MS>` | `5000` | How long to wait for the reopen. |

#### `disconnect`

Explicitly close the port; auto-reconnect pauses until `connect`. Use this to
hand the device to another tool (`flashrom`, a vendor flasher) without
killing the daemon — the daemon remembers the explicit-disconnect state and
won't auto-reopen.

```
tether disconnect [OPTIONS]
```

No subcommand-specific flags.

#### `connect`

Reopen a port closed by `tether disconnect`. No-op if the device wasn't
explicitly disconnected.

```
tether connect [OPTIONS]
```

No subcommand-specific flags.

## `tetherd` reference

```
tetherd --device <[ID=]PATH[,KEY=VAL...]> [OPTIONS]
```

| Flag | Default | Meaning |
|---|---|---|
| `-D, --device <SPEC>` | — | Serial device to manage; repeatable for multiple devices. See spec table below. |
| `-b, --baud <BAUD>` | `115200` | Baud fallback for devices without an inline `baud=`. |
| `--data-bits <N>` | `8` | Data bits fallback: `5`\|`6`\|`7`\|`8`. |
| `--parity <P>` | `none` | Parity fallback: `none`\|`odd`\|`even`. |
| `--stop-bits <N>` | `1` | Stop bits fallback: `1`\|`2`. |
| `--flow-control <F>` | `none` | Flow control fallback: `none`\|`software`\|`hardware`. |
| `-s, --socket <PATH>` | `/tmp/tetherd.sock` | UDS listener path (or `/tmp/tetherd-<NAME>.sock` with `--name`). |
| `--name <NAME>` | — | Tag this daemon; defaults the UDS path to `/tmp/tetherd-<NAME>.sock`. Ignored if `--socket` is given explicitly. |
| `--no-uds` | off | Disable the UDS listener (TCP only — requires `--tcp`). |
| `--tcp [<HOST:PORT>]` | off | Also listen on TCP. Bare `--tcp` = `0.0.0.0:5557`. |
| `--auth-token <TOKEN>` | random, logged | Auth token for TCP clients. |
| `--buffer-capacity <BYTES>` | `65536` | Ring buffer size per device. |
| `--log-dir <DIR>` | `~/Library/Logs/tether` (macOS), `$XDG_STATE_HOME/tether/log` or `~/.local/state/tether/log` (Linux) | Where the [log files](#log-file) go. Same as `TETHER_LOG_DIR`. |
| `--log-max-mb <MB>` | `100` | Per device; the oldest files are deleted beyond this. |
| `--no-log` | off | Keep no log files. Same as `TETHER_NO_LOG=1`. |

### Log file

`tetherd` writes what each device prints, and everything sent to it, to
`<log-dir>/<device id>/<start time>-<pid>.log`. So does the private daemon behind
`tether /dev/ttyUSB0`. Read it with [`tether log --since`](#log), `grep` or `less`:

```
2027-01-03T03:12:45.123+09:00 < Kernel panic - not syncing
2027-01-03T08:30:02.410+09:00 > [tether exec kim@mac] dmesg
2027-01-03T08:31:10.007+09:00 * disconnected: EOF
```

- **`<` from the device.** The time is when the line began. Colour codes are
  removed; bytes that aren't text appear as `\x00`. A line the device leaves
  unfinished for a second (a prompt, the last words before a hang) is written as
  it is, and the rest of it as a line of its own.
- **`>` to the device**, one line per Enter, with the command used (`tether shell`
  is someone typing) and `TETHER_USER` or `user@host`. The name is what the client
  says, so it is no proof. Large binary transfers are only counted.
- **`*` what happened to the port**: connected, disconnected, reset through
  DTR/RTS, BREAK, changed settings, `tetherd` started and stopped.

**Passwords.** What is typed while the device's line ends like `Password:` is not
written. That is a guess from the text: a secret typed anywhere else, or printed by
the device, does end up in the file. Files can only be read by the user who runs
`tetherd`, but over `--tcp` anyone with the token can read them through
`tether log`. `--no-log` turns them off.

**Size.** A new file begins every `--log-max-mb` / 10; the oldest are deleted. You
can delete files at any time, also while `tetherd` runs. If the disk is full or
slow, `tetherd` carries on, and the log says how much is missing.

### `-D` spec forms

Each `-D`/`--device` flag takes `[ID=]PATH[,KEY=VAL,...]`:

```
/dev/ttyUSB0                                  bare path — id derived from the basename
                                               (tty./cu. prefix stripped, e.g. ttyUSB0)
board0=/dev/ttyUSB0                           explicit id (recommended once you run >1 board)
board0=/dev/ttyUSB0,baud=921600,parity=odd    per-device inline overrides
```

Inline keys — all optional, falling back to the matching global flag when
omitted:

| Key | Values | Meaning |
|---|---|---|
| `baud` | integer | Baud rate for this device. |
| `data-bits` | `5`\|`6`\|`7`\|`8` | Data bits. |
| `parity` | `none`\|`odd`\|`even` | Parity. |
| `stop-bits` | `1`\|`2` | Stop bits. |
| `flow` | `none`\|`software`\|`hardware` | Flow control. |
| `pty` / `pty=<PATH>` | — | Also expose a daemon-side virtual serial port for a non-tether tool. Bare `pty` links at `/tmp/tether-<id>.pty`; `pty=<PATH>` uses your own path. A PTY has no modem lines or real baud — DTR/RTS auto-reset and mid-stream baud changes aren't forwarded through it. |
| `shell` | `posix`\|`uboot`\|`nsh`\|`none` (default: recognised from the output, else `posix`) | Console personality; rarely needed. `uboot` forces CR-only framing for `exec`/`run` and defaults `newline=cr`; `nsh` (NuttX) makes `exec` fit NSH's short line limit and defaults `newline=cr` and `prompt=nsh> `; `none` means no shell: `exec` waits for `prompt=` if that is set, else refuses immediately. |
| `prompt` | regex | Default `-u` for `run`/`sync`. Must not contain a comma (the spec is comma-delimited). |
| `newline` | `lf`\|`cr`\|`crlf`\|`none` | Default line terminator for `run`/`exec`. |

These settings are reported back in `tether list-devices` / `tether status`
(`shell`, `prompt`, `newline` fields).

```sh
tetherd -D /dev/ttyUSB0                                        # single device, defaults
tetherd -D /dev/ttyUSB0 --tcp                                  # expose over TCP too
tetherd -D 'board0=/dev/ttyUSB0' -D 'board1=/dev/ttyUSB1,baud=9600'   # multi-device
tetherd -D 'board=/dev/ttyUSB0,shell=uboot,prompt==> ',newline=cr'    # console personality
```

## Exit codes

| Code | Meaning |
|---|---|
| `0` | ok / matched |
| `1` | usage error (bad or missing flags/args) |
| `2` | protocol/RPC error (any JSON-RPC error not covered by a code below, e.g. `-32015 ambiguous_device`, `-32009 device_not_found`) |
| `3` | connection error (couldn't dial the socket — daemon down, wrong `-s`, etc.) |
| `4` | device disconnected (USB unplugged, or the device is explicitly `disconnect`ed) |
| `5` | buffer overflow (no match within the 1 MiB search window; not related to `--max-output-bytes`, which only truncates) |
| `6` | lock contention (another session holds the writer lock; a one-line explanation goes to stderr) |
| `7` | unauthorized (TCP transport: `--auth-token`/`TETHER_AUTH_TOKEN` missing or wrong) |
| `8` | `exec` ran, but the console reports no numeric status (only a prompt, or a non-POSIX shell; `exit_code: null` in `--json`) — see [EXEC_NONPOSIX_SHELLS.md](EXEC_NONPOSIX_SHELLS.md) |
| `124` | timeout (no match within `--timeout-ms`); what arrived until then is still printed |

Two commands additionally **pass through a child/device exit status** instead
of using the table above:

- `exec` exits with the **device command's own status** (like `ssh`) — a
  non-zero exit usually means your device command failed, not `tether`.
- `pty -- <EXEC>...` exits with `<EXEC>`'s own status once it exits (a
  signal death is reported as `1`).

With `--json`, a failure of tether itself is an object on stdout, and the message
also goes to stderr:

```json
{"error": "timeout", "message": "...", "output": "what arrived so far", "truncated": false, "end_seq": 5120}
```

`error` is one of `usage` (1), `protocol` (2), `connection` (3),
`device_disconnected` (4), `buffer_overflow` (5), `lock_contention` (6),
`unauthorized` (7), `timeout` (124). `output`, `truncated` and `end_seq` come with
`timeout` and `buffer_overflow` only. A result without `error` means the exit code
is the device command's own. Arguments that can't be parsed at all are reported
as text on stderr.

## Environment variables

| Variable | Effect |
|---|---|
| `TETHER_SOCKET` | Same as `--socket`. Ignored with `-s`, `--name` or `-D`. |
| `TETHER_DEVICE` | Same as `--device-id`. Ignored with `-d` or `-D`. |
| `TETHER_USER` | Your name in the log file, next to what you type. Default: `user@host`. |
| `TETHER_LOG_DIR` | Where the log files are: same as `tetherd --log-dir`. `tether log --since` uses it when no daemon is running. |
| `TETHER_NO_LOG=1` | Same as `tetherd --no-log`; also applies to `tether /dev/ttyUSB0`. |
| `TETHER_NONINTERACTIVE=1` | Same as `--no-interactive`. |
| `TETHER_AUTH_TOKEN` | Same as `--auth-token` (client-side, for TCP transport). |
| `TETHER_PTY` | Set by `tether pty -- <EXEC>...` in the spawned child's environment to the virtual port's path (in addition to `{}` substitution in its args). |
| `RUST_LOG` | Log level for `tetherd`'s tracing output (e.g. `RUST_LOG=debug`). Defaults to `info`. Read by the daemon only. |

There is no `tetherd`-side equivalent of `TETHER_AUTH_TOKEN` — pass
`--auth-token` explicitly or let the daemon generate and print one.
