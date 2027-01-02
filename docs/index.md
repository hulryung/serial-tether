---
layout: home

hero:
  name: Serial Tether
  text: One serial port. One daemon. Many clients.
  tagline: A daemon and CLI that lets AI agents and humans share a single serial device. Race-free RPC, raw-mode shell, UDS or TCP, cross-platform.
  actions:
    - theme: brand
      text: Get Started
      link: /GETTING_STARTED
    - theme: alt
      text: Cookbook
      link: /COOKBOOK
    - theme: alt
      text: View on GitHub
      link: https://github.com/hulryung/serial-tether

features:
  - title: One port, many clients
    details: A human's raw-mode shell, an AI agent's JSON-RPC, and a logger's tail all attach to the same /dev/ttyUSB0 at once. No "agent mode" that locks the operator out.
  - title: exec with real exit codes
    details: "tether exec prints a command's output and exits with its status, like ssh. Linux shells, U-Boot, NuttX, ESP-IDF and Zephyr are recognised without configuration."
  - title: Virtual serial ports
    details: "tether pty bridges a client-side PTY to the shared port — hand any flasher its own /dev/pts device, port lives exactly as long as the tool does."
  - title: Remote by default
    details: Native TCP transport with token auth, identical wire format to the local Unix socket — same commands whether the daemon is local or across the lab.
  - title: Race-free run
    details: run takes the writer lock, marks the ring-buffer head before writing, and matches from there. No client-side send-then-expect guessing.
  - title: Zero-config start
    details: Run tether and start typing. Commands from other terminals, scripts and agents join your open session by themselves.
---

## Why

Embedded development means a lot of staring at a serial console — kicking a
bootloader, reading kernel logs, exercising firmware against a corner case.
Increasingly an AI coding agent wants to do that staring too: react to a
stack trace, set a U-Boot env var, drive a board through a regression suite.
The naïve loop — *agent describes a command in chat → human copies it into
`tio` → human pastes the output back* — is slow, brittle, and pointless.

Serial Tether's job is to hand that loop directly to the agent **without
elbowing the human out**. The daemon takes ownership of `/dev/ttyUSB0` once;
from there, AI agents, humans, and scripts/CI all share the same port at the
same time — see [OVERVIEW](/OVERVIEW) for the full mental model.

![Without tether one program holds the port; with tether you, an AI agent and scripts use it at once](../assets/why.png)

## Install

All four paths give you the same two binaries: `tetherd` (daemon) and
`tether` (client).

::: code-group

```sh [Homebrew]
brew install hulryung/tether/serial-tether
```

```sh [cargo]
cargo install serial-tether
```

```sh [curl]
curl -fsSL https://github.com/hulryung/serial-tether/releases/latest/download/serial-tether-installer.sh | sh
```

```sh [From source]
git clone https://github.com/hulryung/serial-tether
cd serial-tether
cargo build --workspace --release
```

:::

## Use

```sh
# You: open the port and type (Ctrl-A Q quits)
tether /dev/ttyUSB0

# Meanwhile, a script or an AI agent in another terminal
tether exec "uname -a"        # the output, and the command's exit status
tether log                    # what the board printed so far

# For AI agents: a one-page guide
tether agents
```

Keep the port available without an open terminal: `tether start`. Share it with
another machine: `tetherd -D /dev/ttyUSB0 --tcp`. The
[Getting Started](/GETTING_STARTED) guide has the full walkthrough, and
[Setting up an AI agent](/AI_AGENT_GUIDE) the text to give your agent.

## Demo

You type in one terminal while an AI agent runs commands on the same port. You
see what it does, and it can read what you did.

<AsciinemaPlayer src="/split_demo.cast" :rows="26" :cols="112" auto-play />

### For people

Run `tether` in a second terminal and it joins the first. `status` shows who is
connected, `log` what the board printed.

<AsciinemaPlayer src="/dual_shell_demo.cast" :rows="26" :cols="112" />

### For AI agents and scripts

`exec` prints the output and exits with the command's status. `--json` and clear
timeouts make it easy to build on.

<AsciinemaPlayer src="/cli_demo.cast" :rows="26" :cols="92" />

### Several boards

One `tetherd` can own several ports. Pick a board with `-d`; each has its own log
and its own queue.

<AsciinemaPlayer src="/multi_device_demo.cast" :rows="28" :cols="92" />

These are real recordings. The boards are NuttX in its simulator and a Linux
shell, and the agent's commands are scripted.
