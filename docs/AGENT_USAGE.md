# tether for AI agents

`tether` gives you the serial console of a board. A daemon (`tetherd`) owns the
port, so people and other agents can use it at the same time as you. This page
is all you need; `tether agents` prints it.

## Start here

```sh
tether exec "uname -a"      # prints the command's output, exits with its status
```

No setup and no prompt pattern. It works at a Linux shell, U-Boot, NuttX, and
consoles that only have a prompt (ESP-IDF, Zephyr, monitors).

```sh
tether status               # which device, is it connected, who else is on it
tether log                  # what the board printed before you looked (last 100 lines)
tether log -n 500           # further back: boot log, crash dump
```

Something happened hours ago, or the daemon was restarted? `log` also reads the
log file, which has the time of every line (`<` from the board), who typed what
(`>`), and when the port came and went (`*`):

```sh
tether log --since 8h --grep '(?i)panic|fault|assert|reset'   # when was it?
tether log --since 03:10 --until 03:15                        # what led to it?
```

- "daemon serves N devices": add `-d <id>`; `tether list-devices` shows the ids.
- No daemon found: ask the person to run `tether /dev/ttyUSB0` and leave it
  open, or start `tetherd -D /dev/ttyUSB0` yourself. `tether ports` lists ports.
  Never open the port with another tool, and never kill a running `tetherd`:
  someone may be using it.

## Results

Add `--json` when you parse the result:

```json
{"output": "Linux board 6.1.0\r\n", "exit_code": 0, "duration_ms": 41, "truncated": false}
```

If tether itself failed, there is an `error` field instead of an `exit_code`:

```json
{"error": "timeout", "message": "...", "output": "what arrived until then", "truncated": false, "end_seq": 5120}
```

| Exit | `error` | What to do |
|---|---|---|
| command's own | | `exec` passes on the device's status |
| 8 | | The command ran, but this console reports no status (`exit_code` is null). Judge by the output |
| 124 | `timeout` | See below |
| 1 | `usage` | Fix the command line |
| 2 | `protocol` | Read the message, often a wrong or missing `-d` |
| 3 | `connection` | No daemon there |
| 4 | `device_disconnected` | Unplugged or released. Retry later, or `tether reconnect`; if `status` says "released", a person did that on purpose: leave it |
| 5 | `buffer_overflow` | Too much output without a match. Use a more specific command |
| 6 | `lock_contention` | Someone is flashing. Wait, don't force |
| 7 | `unauthorized` | `TETHER_AUTH_TOKEN` is missing or wrong |

A device command can exit with these numbers too. With `--json`, the `error`
field tells the two apart.

## Timeouts

`exec` waits 5 s. Give slow commands more: `--timeout-ms 60000`. After a
timeout you still get the output so far, and **the command may still be running**:

```sh
tether log -n 20            # what is on the console now?
tether send $'\x03'         # Ctrl-C, if it is stuck
```

If the console wants a login, a password or a y/n answer, use `send`, then `log`.

## When `exec` doesn't fit

```sh
# Send something and wait for a pattern (regex; --literal for plain text)
tether run "boot" --newline cr -u "login: " --timeout-ms 60000

# Act first, wait separately. --from-seq makes sure a fast reply isn't missed
seq=$(tether --json send "reboot" --newline cr | jq .sent_at_seq)
tether expect "login: " --from-seq "$seq" --timeout-ms 60000

tether sync                 # press Enter and print the prompt
```

`run` exits 0 when the pattern appears, whether or not the command worked. With
`expect`, don't wait for text that is in the command itself: the console echoes
what you type, and that already matches.

## Rules

- **Never send `crlf` to U-Boot**: it runs the command twice. Use `cr`.
- Output is kept to the last 64 KiB (`exec`) or 8 KiB (`run`, `expect`);
  `truncated` tells you. Ask the device for less (`grep`, `tail`) before raising
  `--max-output-bytes`.
- The console is shared. What you type is visible to everyone, and a person may
  type between your commands, so don't assume the working directory or variables
  are as you left them. Put steps that belong together in one
  `exec "cd /x && ./y"`.
- Ask before you flash, erase, change U-Boot variables, or reset a board that
  someone else is using.

## Other tasks

```sh
tether reset --esp32-run                    # reboot an ESP32 (see reset --help)
tether pty --lock -- flasher --port {}      # let another tool use the port, alone
tether config --baud 921600                 # garbled output: wrong baud rate
```

Remote board or fixed device: set these once instead of passing flags.

```sh
export TETHER_SOCKET=tcp://lab-host:5557  TETHER_AUTH_TOKEN=...  TETHER_DEVICE=board1
export TETHER_USER=claude                 # your name in the log, next to what you typed
```

Every flag: `tether <command> --help`.
