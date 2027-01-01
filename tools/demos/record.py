#!/usr/bin/env python3
"""Record the demo casts by really running tether.

Nothing on screen is typed up by hand: each scene starts a board (NuttX built
for its simulator, and a BusyBox shell for the Linux board), drives tmux panes
key by key, and stores what tmux drew as an asciinema v2 cast.

usage:
    cargo build --release --workspace
    python3 tools/demos/record.py --nuttx path/to/nuttx [scene ...]

Writes docs/public/<scene>.cast. See README.md here for building NuttX and for
render.py, which turns the casts into the GIFs in assets/.

Needs Linux, root (it creates /dev/ttyUSB0), tmux, socat and busybox.
"""

import argparse
import codecs
import fcntl
import json
import os
import pty
import random
import re
import select
import signal
import struct
import subprocess
import termios
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BIN = ROOT / "target/release"
OUT = ROOT / "docs/public"

YOU, AI, MORE = "#4ade80", "#c084fc", "#60a5fa"
TMUX = ["tmux", "-L", "tether-demo", "-f", "/dev/null"]
# tmux gives a new pane the environment of whoever asked for it.
ENV = {
    "PATH": f"{BIN}:/usr/bin:/bin",
    "HOME": "/tmp",
    "TERM": "xterm-256color",
    "LANG": "C.UTF-8",
    "RUST_LOG": "warn",  # tetherd's log lines would land in the middle of its banner
}


def tmux(*args):
    return subprocess.run(
        [*TMUX, *args], check=True, capture_output=True, text=True, env=ENV
    ).stdout


class Board:
    """A program behind a virtual serial port at a fixed path."""

    def __init__(self, path, command, wiring):
        if os.path.lexists(path) and not os.path.islink(path):
            raise SystemExit(f"{path} is a real device; not touching it")
        self.path = path
        self.proc = subprocess.Popen(
            ["socat", f"PTY,link={path},raw,echo=0", f"EXEC:{command},{wiring}"],
            stderr=subprocess.DEVNULL,
        )
        while not os.path.exists(path):
            time.sleep(0.02)

    def stop(self):
        self.proc.terminate()
        self.proc.wait()


class Scene:
    def __init__(self, name, title, cols, rows):
        self.name, self.title, self.cols, self.rows = name, title, cols, rows
        self.events, self.panes, self.boards = [], [], []
        self.rng = random.Random(name)

    # --- setup -------------------------------------------------------------
    def board(self, path, command, wiring="pipes"):
        self.boards.append(Board(path, command, wiring))

    def start(self, *labels, split="-h"):
        shell = ["bash", "--norc", "--noprofile"]
        tmux("new-session", "-d", "-x", str(self.cols), "-y", str(self.rows), *shell)
        for _ in labels[1:]:
            tmux("split-window", split, *shell)
        self.panes = tmux("list-panes", "-F", "#{pane_id}").split()
        opts = {
            "status-position": "bottom",
            "status-style": "bg=#1e293b,fg=#f8fafc",
            "status-left-length": str(self.cols),
            "status-left": "",
            "status-right": "",
            "window-status-format": "",
            "window-status-current-format": "",
            "pane-border-style": "fg=#475569",
            "pane-active-border-style": "fg=#475569",
            "pane-border-status": "top",
            "pane-border-format": " #{@label} ",
            "escape-time": "0",
        }
        for key, value in opts.items():
            tmux("set", "-g", key, value)
        # Only sequences every terminal emulator (and render.py) understands.
        tmux("set", "-ga", "terminal-overrides", ",*:rep@:indn@:rin@:ech@:Tc")
        for pane, (label, color) in zip(self.panes, labels):
            tmux("set", "-p", "-t", pane, "@label", f"#[fg={color},bold]{label}#[default]")
            tmux("send-keys", "-t", pane, "PS1='\\[\\e[1;38;5;75m\\]$\\[\\e[0m\\] '; clear", "Enter")
        time.sleep(0.5)
        for pane in self.panes:
            tmux("clear-history", "-t", pane)
        self._attach()
        time.sleep(0.6)

    def _attach(self):
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            time.sleep(0.2)  # let the parent set the window size
            os.execvpe("tmux", [*TMUX, "attach"], ENV)
        fcntl.ioctl(
            self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", self.rows, self.cols, 0, 0)
        )
        self.t0, self.stop_reading = None, False
        self.reader = threading.Thread(target=self._read)
        self.reader.start()

    def _read(self):
        decoder = codecs.getincrementaldecoder("utf-8")("replace")
        while not self.stop_reading:
            if not select.select([self.fd], [], [], 0.05)[0]:
                continue
            try:
                data = os.read(self.fd, 65536)
            except OSError:
                return
            now = time.monotonic()
            self.t0 = self.t0 or now
            text = decoder.decode(data)
            if text:
                self.events.append([round(now - self.t0, 3), "o", text])

    # --- acting ------------------------------------------------------------
    def say(self, text):
        """The caption in the bottom line."""
        tmux("set", "-g", "status-left", f" {text}")
        time.sleep(1.3)

    def type(self, pane, text, enter=True):
        tmux("select-pane", "-t", self.panes[pane])
        for ch in text:
            # A trailing ";" would end the tmux command.
            tmux("send-keys", "-t", self.panes[pane], "-l", "\\;" if ch == ";" else ch)
            time.sleep(0.035 + self.rng.random() * 0.035)
        if enter:
            time.sleep(0.3)
            self.key(pane, "Enter")

    def key(self, pane, *keys):
        tmux("send-keys", "-t", self.panes[pane], *keys)

    def screen(self, pane):
        return tmux("capture-pane", "-p", "-t", self.panes[pane])

    def wait(self, pane, pattern, timeout=10):
        """Until the pane's last non-empty line matches."""
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            lines = self.screen(pane).rstrip().split("\n")
            if re.search(pattern, lines[-1]):
                return
            time.sleep(0.03)
        raise SystemExit(f"{self.name}: no {pattern!r} in:\n{self.screen(pane)}")

    def shell(self, pane, command, hold=1.5):
        """Type a command at the pane's own shell and wait for it to finish."""
        self.type(pane, command)
        time.sleep(0.15)
        self.wait(pane, r"^\$$")
        if re.search(r"^bash: ", self.screen(pane), re.M):
            raise SystemExit(f"{self.name}: shell error in:\n{self.screen(pane)}")
        time.sleep(hold)

    def console(self, pane, command, hold=1.2):
        """Type at the board, through an open tether terminal."""
        self.type(pane, command)
        time.sleep(0.15)
        self.wait(pane, r"^nsh>$")
        time.sleep(hold)

    # --- teardown ----------------------------------------------------------
    def finish(self, hold=3.0):
        time.sleep(hold)
        length = time.monotonic() - self.t0
        self.stop_reading = True
        self.reader.join()
        self.close()
        header = {
            "version": 2,
            "width": self.cols,
            "height": self.rows,
            "title": self.title,
            "env": {"TERM": "xterm-256color", "SHELL": "/bin/bash"},
        }
        events = [*self.events, [round(length, 3), "o", ""]]
        path = OUT / f"{self.name}.cast"
        with open(path, "w") as f:
            for item in [header, *events]:
                f.write(json.dumps(item, ensure_ascii=False) + "\n")
        print(f"{path.relative_to(ROOT)}: {length:.1f}s, {len(events)} events")

    def close(self):
        if getattr(self, "pid", None):
            os.kill(self.pid, signal.SIGKILL)
            os.waitpid(self.pid, 0)
            os.close(self.fd)
            self.pid = None
        subprocess.run([*TMUX, "kill-server"], capture_output=True)
        for board in self.boards:
            board.stop()


PORT = "/dev/ttyUSB0"


def split_demo(nuttx):
    s = Scene("split_demo", "You and an AI agent on one serial port", 112, 26)
    s.board(PORT, nuttx)
    s.start(("YOU", YOU), ("AI AGENT", AI))
    try:
        s.say("You open the board's serial port, as with tio or screen.")
        s.type(0, f"tether {PORT}")
        time.sleep(0.8)
        s.key(0, "Enter")
        s.wait(0, "^nsh>$")
        s.console(0, "hello")
        s.say("Your AI agent uses the same port. Nobody has to close anything.")
        s.shell(1, 'tether exec "uname -a"', hold=2)
        s.say("You see what the agent runs. It gets the output and the exit status.")
        s.shell(1, 'tether exec "cat /data/log"', hold=2)
        s.say("You can type at any time...")
        s.console(0, "mkrd -m 1 64")
        s.console(0, "ls /dev/ram1")
        s.say("...and the agent can read what happened on your side.")
        s.shell(1, "tether log -n 4", hold=2)
        s.say("One serial port, shared by you and your AI agent.")
        s.finish()
    finally:
        s.close()


def dual_shell_demo(nuttx):
    s = Scene("dual_shell_demo", "tether for people: two terminals, one port", 112, 26)
    s.board(PORT, nuttx)
    s.start(("TERMINAL 1", YOU), ("TERMINAL 2", MORE))
    try:
        s.say("Open the port and type.")
        s.type(0, f"tether {PORT}")
        time.sleep(0.8)
        s.key(0, "Enter")
        s.wait(0, "^nsh>$")
        s.console(0, "hello")
        s.say("A second terminal joins by itself: just run tether.")
        s.type(1, "tether")
        time.sleep(0.8)
        s.key(1, "Enter")
        s.wait(1, "^nsh>$")
        time.sleep(0.5)
        s.say("Both can type, and both see everything.")
        s.console(1, "uptime")
        s.console(0, "echo hi from terminal 1")
        s.say("Ctrl-A Q leaves. The other terminal stays connected.")
        s.key(1, "C-a")
        time.sleep(0.2)
        s.key(1, "q")
        s.wait(1, r"^\$$")
        time.sleep(1)
        s.say("status: what is connected, and who is using it.")
        s.shell(1, "tether status", hold=2)
        s.say("log: what the board printed so far.")
        s.shell(1, "tether log -n 5", hold=1)
        s.finish()
    finally:
        s.close()


def cli_demo(nuttx):
    s = Scene("cli_demo", "tether for AI agents and scripts", 92, 26)
    s.board(PORT, nuttx)
    daemon = subprocess.Popen(
        [BIN / "tetherd", "-D", PORT], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    )
    s.start(("AI AGENT OR SCRIPT", AI))
    try:
        s.say("An agent starts here: a one-page guide.")
        s.shell(0, "tether agents | head -n 12", hold=3)
        s.type(0, "clear")
        time.sleep(0.4)
        s.say("exec prints the command's output. No prompt pattern to configure.")
        s.shell(0, 'tether exec "uname -a"', hold=2)
        s.say("It exits with the status the board reported, like ssh.")
        s.shell(0, 'tether exec "test -e /dev/ram0" && echo found', hold=1.5)
        s.shell(0, 'tether exec "test -e /dev/ram7" || echo missing', hold=2)
        s.say("--json for programs.")
        s.shell(0, 'tether --json exec "cat /data/log"', hold=2.5)
        s.say("A command that hangs ends in a clear error, not in silence.")
        s.shell(0, 'tether exec "sleep 60" --timeout-ms 1000', hold=1)
        s.finish()
    finally:
        s.close()
        daemon.terminate()
        daemon.wait()


def multi_device_demo(nuttx):
    s = Scene("multi_device_demo", "One daemon, two boards", 92, 28)
    linux = "unshare --uts sh -c 'hostname gateway; cd /; PS1=\"gateway# \" exec busybox sh'"
    script = "/tmp/tether-demo-linux.sh"
    Path(script).write_text(f"#!/bin/sh\nexec {linux}\n")
    os.chmod(script, 0o755)
    s.board(PORT, nuttx)
    s.board("/dev/ttyUSB1", script, "pty,setsid,ctty,raw,echo=0")
    s.start(("LAB MACHINE", MORE), ("AI AGENT", AI), split="-v")
    try:
        s.say("One daemon can own several ports. Give each a name.")
        s.type(0, f"tetherd -D sensor={PORT} -D gateway=/dev/ttyUSB1")
        time.sleep(2.5)
        s.say("Everyone picks a board with -d.")
        s.shell(1, "tether list-devices", hold=2)
        s.say("The sensor runs NuttX, the gateway Linux. exec works on both.")
        s.shell(1, 'tether -d sensor exec "uname -a"', hold=1.5)
        s.shell(1, 'tether -d gateway exec "hostname; uname -s"', hold=1.5)
        s.type(1, "clear")
        time.sleep(0.4)
        s.say("status shows what is on each port.")
        s.shell(1, "tether -d sensor status", hold=1)
        s.shell(1, "tether -d gateway status", hold=1)
        s.finish()
    finally:
        s.close()
        os.unlink(script)


SCENES = [split_demo, dual_shell_demo, cli_demo, multi_device_demo]

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--nuttx", required=True, help="NuttX simulator binary")
    parser.add_argument("scene", nargs="*", help=", ".join(f.__name__ for f in SCENES))
    args = parser.parse_args()
    for scene in SCENES:
        if not args.scene or scene.__name__ in args.scene:
            scene(os.path.abspath(args.nuttx))
