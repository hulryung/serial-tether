# Serial Tether

![serial-tether: one serial port, shared by you, your AI agent and your scripts](assets/banner.png)

> Use one serial console together: you in a terminal, an AI agent, and your
> scripts, all at the same time.

A serial port normally belongs to one program. Here a small daemon (`tetherd`)
owns it, and every `tether` command connects to that daemon. Nobody has to close
their terminal so that someone else can run a command.

![Without tether one program holds the port; with tether you, an AI agent and scripts use it at once](assets/why.png)

**Site**: <https://hulryung.github.io/serial-tether/> · **Demo**: <https://hulryung.github.io/serial-tether/#demo>

![You type in a tether terminal while an AI agent runs tether exec on the same port; each sees what the other did](assets/split_demo.gif)

## Install (macOS / Linux)

```sh
brew install hulryung/tether/serial-tether     # Homebrew
cargo install serial-tether                    # or with a Rust toolchain
```

Or download a pre-built binary:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/hulryung/serial-tether/releases/latest/download/serial-tether-installer.sh | sh
```

From source: `cargo build --workspace --release`, then look in `target/release/`.

## For you

```sh
tether                        # finds the USB serial port, opens a terminal
tether /dev/ttyUSB0 -b 9600   # or name the port and speed
```

Type as in `tio` or `screen`. **Ctrl-A Q** quits, **Ctrl-A ?** shows the other
keys. While it is open, in any other terminal:

```sh
tether tail                   # watch only
tether status                 # what is connected, and who is using it
tether log                    # what the board printed so far
tether exec "uname -a"        # one command: prints its output, exits with its status
```

They find your open terminal by themselves; there is nothing to configure.

![A second terminal joins the first, both type, then tether status and tether log](assets/dual_shell_demo.gif)

## For your AI agent

Leave your terminal open and tell Claude Code, Codex, Cursor, …:

> The board's serial console is available through the `tether` command. Run
> `tether agents` first; it prints a one-page guide.

From then on the agent runs `tether exec "<command>"` and gets the output and the
exit status, while you see everything it does in your terminal. There is no
prompt pattern to configure: Linux shells, U-Boot, NuttX and plain prompts such
as ESP-IDF and Zephyr are recognised from what the console prints.

![The agent's command appears in your terminal; the agent gets only its output and exit status](assets/usage-model.png)

To make it permanent, add those lines to `AGENTS.md` or `CLAUDE.md`. More in
[Setting up an AI agent](docs/AI_AGENT_GUIDE.md).

## Keep it running

The daemon behind `tether /dev/ttyUSB0` ends when you quit that terminal. To keep
the port, and the log, available all the time, run it in the background:

```sh
tether start /dev/ttyUSB0 -b 115200   # the first time: names the port and speed
tether stop                           # releases the port
tether start                          # from then on
```

Every command above then works the same way. The board is saved in
`~/.config/tether/config.toml`, which you can edit. It may be unplugged when the
daemon starts, and is found again when it comes back under another name
(`ttyUSB0` as `ttyUSB1`).

**Several boards:** give them names, and pick one with `-d`:

```sh
tether start board0=/dev/ttyUSB0 board1=/dev/ttyUSB1,baud=921600
tether -d board1 exec "version"
```

![One daemon with a NuttX board and a Linux board](assets/multi_device_demo.gif)

After a reboot, run `tether start` again. To run the daemon in the foreground
instead, for example under systemd, use `tetherd`: without arguments it reads the
same file, and `tetherd -D /dev/ttyUSB0` needs none.

**Adapters without a serial number** (many CH340 ones) look all the same. With two
of them on Linux, use the name of the USB socket: `ls /dev/serial/by-path/`.
`/dev/serial/by-id/...` names work too.

**Another machine:** run `tetherd` with `--tcp`. The daemon prints a token for clients to use:

```sh
tetherd -D /dev/ttyUSB0 --tcp

export TETHER_SOCKET=tcp://lab-host:5557 TETHER_AUTH_TOKEN=<token>   # on the other machine
tether
```

There is no encryption yet; on an untrusted network, tunnel it through SSH or
WireGuard.

## Use other serial tools on the same port

`tether pty` gives minicom, pyserial or a flasher a virtual serial port of its
own, without taking the real one away:

```sh
tether pty -- minicom -D {}                       # {} becomes the port path
tether pty --lock -- flasher --port {} ...        # nobody else can write meanwhile
tether reset --esp32-run                          # reset the board through DTR/RTS
```

A virtual port can't carry baud rate changes or DTR/RTS; use `tether config
--baud` and `tether reset` for those. The full flashing recipe is in the
[Cookbook](docs/COOKBOOK.md#15-flash-through-a-shared-port).

## Documentation

| | |
|---|---|
| [Getting started](docs/GETTING_STARTED.md) | The first ten minutes |
| [Setting up an AI agent](docs/AI_AGENT_GUIDE.md) | What to tell it, how to check it works |
| [Guide for AI agents](docs/AGENT_USAGE.md) | The page `tether agents` prints |
| [Cookbook](docs/COOKBOOK.md) | Boot logs, CI, flashing, remote boards |
| [CLI reference](docs/CLI_REFERENCE.md) | Every command, flag and exit code |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | From symptom to fix |
| [Overview](docs/OVERVIEW.md) · [Protocol](docs/PROTOCOL.md) | How it works, and the JSON-RPC wire format |
| [Changelog](CHANGELOG.md) · [Examples](examples/) | |

Not supported yet: Windows, TLS, resuming a session after a disconnect.

## Development

```sh
cargo test --workspace        # needs `socat`
bash tools/smoke_test.sh      # quick check with a virtual serial pair
```

The demos and pictures are made by the scripts in [`tools/demos`](tools/demos/).

`crates/serial-tether` has the daemon (`src/bin/tetherd/`) and the client
(`src/bin/tether/`); `crates/tether-protocol` has the message types they share.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/license/mit>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
