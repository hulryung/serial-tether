# Setting up an AI agent

For the person who wants Claude Code, Codex, Cursor or another agent to use a
board's serial console. The agent itself reads [the agent guide](AGENT_USAGE.md),
which `tether agents` prints.

## 1. Make the port available

Either keep your own terminal open:

```sh
tether /dev/ttyUSB0
```

or run a daemon that stays up after you close it:

```sh
tetherd -D /dev/ttyUSB0 -b 115200
```

The agent's commands find both without any setting.

## 2. Tell the agent

Put this in the chat, or in `AGENTS.md` / `CLAUDE.md` to make it permanent:

```markdown
## Serial console

The board's serial console is available through the `tether` command.
Run `tether agents` once before you use it; it prints a one-page guide.
Usually all you need is `tether exec "<command>"`.
```

Add what only you know about the board, for example:

```markdown
- The board is `board1`; always pass `-d board1`.
- It runs NuttX. Log in as root, no password.
- Don't change U-Boot variables and don't flash without asking me.
```

You can leave out the flags by setting these where the agent's shell sees them:

| Variable | Instead of |
|---|---|
| `TETHER_DEVICE` | `-d <id>` |
| `TETHER_SOCKET` | `-s <socket or tcp://host:port>` |
| `TETHER_AUTH_TOKEN` | `--auth-token <token>` |

## 3. Check that it works

Ask the agent to run:

```sh
tether status
tether exec "help"          # or "uname -a" on Linux
```

The first should show your port as connected, the second the board's answer. You
should see the command appear in your own terminal.

If `exec` times out, look at the console with `tether log -n 20`. Usually the
board is still booting, waits for a login, or runs at another baud rate. See
[Troubleshooting](TROUBLESHOOTING.md#exec-times-out).

## Working side by side

![The agent's command appears in your terminal; the agent gets only its output and exit status](../assets/usage-model.png)

- You see everything the agent types and everything it gets back. Around its
  commands you also see short `TETHER…` lines: that is how `exec` finds the end of
  the output and the exit status. The agent doesn't get those.
- If you have typed part of a line, the agent's command waits for you to finish or
  clear it, and your terminal says so. After 10 s the agent is told to try later.
  Nothing of yours is run.
- You can type at any time. During an `exec` your keys still reach the board and
  can end up in the agent's command, so wait for the prompt, or press Ctrl-C if
  you want to stop it.
- `tether status` lists who is connected.
- `tether disconnect` releases the port and keeps everyone off it, including the
  agent, until `tether connect`.

## An agent on another machine or in a VM

```sh
tether /dev/ttyUSB0 --tcp              # for as long as your terminal is open
tetherd -D /dev/ttyUSB0 --tcp          # or permanently
```

Both print a token. In the agent's environment:

```sh
export TETHER_SOCKET=tcp://<your-host>:5557 TETHER_AUTH_TOKEN=<token>
```

An agent that can't run commands can speak the [protocol](PROTOCOL.md) directly
over TCP. `exec` is built on `run` inside the client and isn't a method of its
own; use `run` with a prompt pattern.
