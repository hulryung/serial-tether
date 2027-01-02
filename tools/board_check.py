#!/usr/bin/env python3
"""Check tether against a real board, and say what works.

    python3 tools/board_check.py --port /dev/cu.usbserial-0001 --kind linux
    python3 tools/board_check.py --port /dev/cu.usbserial-0001 --kind esp-idf --reset uart

Starts its own `tetherd` on the port, so nothing else may have it open. Commands
sent to the board only read: nothing is written to its flash or file systems.
`--reset` and `--reboot` restart it. See docs/BOARD_TESTING.md.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

LONG = "x" * 180

# good / bad / unknown: a command, what its output must match, its exit code.
# No exit code (None) means the console has none to give.
KINDS = {
    "linux": {
        "shell": None,
        "good": ("uname -s", r"^Linux\s*$", 0),
        "bad": ("sh -c 'exit 3'", r"^\s*$", 3),
        "unknown": ("tether-no-such-command", r"not found", 127),
        "long_output": ("i=1; while [ $i -le 1500 ]; do echo line $i; i=$((i+1)); done", 1500),
        "long_command": (f"echo {LONG}", LONG),
        "slow": ("sleep 4", 0),
        "reboot": "reboot",
    },
    "uboot": {
        "shell": "uboot",
        "good": ("version", r"U-Boot", 0),
        "bad": ("false", r"^\s*$", 1),
        "unknown": ("tethernosuch", r"Unknown command", 1),
        "long_output": ("help", 20),
        "long_command": (f"echo {LONG}", LONG),
        "slow": ("sleep 4", 0),
        "reboot": "reset",
    },
    "nsh": {
        "shell": "nsh",
        "good": ("echo hello", r"^hello\s*$", 0),
        "bad": ("ls /tether-no-such", r"fail", 1),
        "unknown": ("tethernosuch", r"not found", 1),
        "long_output": ("help", 10),
        "slow": ("sleep 4", 0),
        "reboot": "reboot",
    },
    "esp-idf": {
        "shell": None,
        "good": ("help", r"help", None),
        "unknown": ("tethernosuch", r"[Uu]nrecognized command", None),
    },
    "zephyr": {
        "shell": None,
        "good": ("help", r"(?i)command", None),
        "unknown": ("tethernosuch", r"command not found", None),
    },
}


class Failed(Exception):
    pass


class Skipped(Exception):
    pass


def need(ok, message):
    if not ok:
        raise Failed(message)


def short(text, limit=300):
    text = repr(text)
    return text if len(text) <= limit else text[: limit // 2] + " … " + text[-limit // 2 :]


class Board:
    def __init__(self, args, tmp):
        self.args = args
        self.kind = KINDS[args.kind]
        self.sock = os.path.join(tmp, "d.sock")
        self.log_path = os.path.join(tmp, "tetherd.log")
        find = lambda name: (
            os.path.join(args.bin, name) if args.bin else shutil.which(name)
        ) or sys.exit(f"{name} not found; install tether or pass --bin target/release")
        self.tether, tetherd = find("tether"), find("tetherd")
        with open(self.log_path, "w") as log:
            self.daemon = subprocess.Popen(
                [tetherd, "-D", f"board={args.port},baud={args.baud}", "-s", self.sock],
                stdout=log, stderr=log,
            )

    def close(self):
        self.daemon.terminate()
        self.daemon.wait()

    def cli(self, *cmd, timeout=90):
        r = subprocess.run(
            [self.tether, "-s", self.sock, *cmd],
            stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout,
        )
        return r.returncode, r.stdout.decode(errors="replace"), r.stderr.decode(errors="replace")

    def json(self, *cmd):
        code, out, err = self.cli("--json", *cmd)
        try:
            return code, json.loads(out)
        except ValueError:
            raise Failed(f"`tether {' '.join(cmd)}` gave no JSON (exit {code}): {short(out + err)}")

    def exec(self, cmd, timeout_ms=10000):
        return self.json("exec", cmd, "--timeout-ms", str(timeout_ms))

    def device(self):
        return self.json("list-devices")[1]["devices"][0]

    def seq(self):
        return self.json("status")[1]["buffer"]["head_seq"]

    def since(self, seq):
        return self.json("log", "--from-seq", str(seq), "-n", "2000")[1].get("output", "")

    def wait_for(self, seq, pattern, seconds):
        """What was printed since `seq`, as soon as it matches; else whatever there is."""
        end = time.time() + seconds
        while True:
            out = self.since(seq)
            if re.search(pattern, out) or time.time() > end:
                return out
            time.sleep(0.1)

    def same(self, code, v, pattern, status, cmd):
        """One `exec` result: right output, right status, and no echo or prompt in it."""
        out = v.get("output", "")
        need("error" not in v, f"{v.get('message')}; printed {short(out)}")
        need(re.search(pattern, out, re.M), f"unexpected output {short(out)}")
        need(v["exit_code"] == status, f"exit_code {v['exit_code']}, expected {status}")
        need(code == (8 if status is None else status), f"tether exited {code}")
        first = out.strip().splitlines()[0] if out.strip() else ""
        need(not first.rstrip().endswith(cmd), f"the typed command is in the output: {short(out)}")
        prompt = (self.device().get("detected_prompt") or "").strip()
        need(len(prompt) < 3 or prompt not in out, f"the prompt is in the output: {short(out)}")


# ---- checks: each returns a remark, or raises ----


def check_connect(b):
    end = time.time() + 5
    while not os.path.exists(b.sock):
        need(b.daemon.poll() is None and time.time() < end, "tetherd did not start: " + tail(b))
        time.sleep(0.05)
    while not b.device()["connected"]:
        need(time.time() < end, "port did not open (in use by another program?): " + tail(b))
        time.sleep(0.1)


def tail(b):
    with open(b.log_path) as f:
        return short(f.read()[-400:], 400)


def check_recognised(b):
    code, v = b.exec(b.kind["good"][0])
    if re.search(r"(login|Password): *$", v.get("output", "")):
        raise Failed("the board is at a login. Log in with `tether <port>`, quit with Ctrl-A Q, run again")
    d = b.device()
    prompt = d.get("detected_prompt")
    need(d.get("detected_shell") == b.kind["shell"], f"taken for {d.get('detected_shell')!r}; prompt {prompt!r}")
    need(prompt, f"no prompt recognised; exec printed {short(v.get('output', ''))}")
    need(prompt.isprintable(), f"control characters in the prompt: {prompt!r}")
    return f"prompt {prompt!r}"


def check_command(key):
    def check(b):
        if key not in b.kind:
            raise Skipped("this console has no exit status")
        cmd, pattern, status = b.kind[key]
        b.same(*b.exec(cmd), pattern, status, cmd)
        return f"`{cmd}`"
    return check


def check_repeat(b):
    cmd, pattern, status = b.kind["good"]
    times, bad = [], []
    for i in range(b.args.repeat):
        t = time.time()
        try:
            b.same(*b.exec(cmd), pattern, status, cmd)
        except Failed as e:
            bad.append(f"#{i + 1}: {e}")
        times.append(time.time() - t)
    need(not bad, f"{len(bad)} of {b.args.repeat} went wrong; {bad[0] if bad else ''}")
    return f"{b.args.repeat} times, median {sorted(times)[len(times) // 2] * 1000:.0f} ms"


def check_parallel(b):
    cmd, pattern, status = b.kind["good"]
    with ThreadPoolExecutor(4) as pool:
        for code, v in pool.map(lambda _: b.exec(cmd, 20000), range(8)):
            b.same(code, v, pattern, status, cmd)
    return "8 commands from 4 clients"


def check_long_output(b):
    if "long_output" not in b.kind:
        raise Skipped("no command for it")
    cmd, least = b.kind["long_output"]
    _, v = b.exec(cmd, 60000)
    need("error" not in v, f"{v.get('message')}")
    lines = v["output"].split("\n")[:-1]
    need(len(lines) >= least, f"{len(lines)} lines, expected {least}")
    if b.args.kind == "linux":
        # Kernel messages may come in between, so compare our lines only.
        ours = [l.strip() for l in lines if re.match(r"line \d+\s*$", l)]
        need(ours == [f"line {i + 1}" for i in range(least)], "lines lost or damaged")
    return f"{len(lines)} lines, {len(v['output'])} bytes"


def check_long_command(b):
    if "long_command" not in b.kind:
        raise Skipped("line length is limited on this console")
    cmd, want = b.kind["long_command"]
    code, v = b.exec(cmd)
    need(v.get("output", "").strip() == want, f"got {short(v.get('output', ''))}")
    return f"{len(cmd)} characters"


def check_timeout(b):
    if "slow" not in b.kind:
        raise Skipped("no command for it")
    cmd, status = b.kind["slow"]
    code, v = b.exec(cmd, 1500)
    need(code == 124, f"exit {code} instead of a timeout")
    need("still running" in v["message"], f"misleading message: {v['message']}")
    time.sleep(4)
    good, pattern, good_status = b.kind["good"]
    b.same(*b.exec(good), pattern, good_status, good)
    b.same(*b.exec(cmd), "", status, cmd)
    return "timed out, recovered, then ran to the end"


def check_cd(b):
    if b.args.kind != "linux":
        raise Skipped("Linux only")
    for where in ("cd /proc", "cd /", "cd"):
        code, v = b.json("run", where, "--timeout-ms", "4000")
        need(code == 0, f"`run \"{where}\"` did not see the prompt: {v.get('message')}")


def check_reboot(b):
    if not b.args.reboot:
        raise Skipped("not asked for (--reboot)")
    if "reboot" not in b.kind:
        raise Skipped("no command for it; use --reset")
    seq = b.seq()
    b.cli("send", b.kind["reboot"], "--newline", "cr")
    good, pattern, status = b.kind["good"]
    time.sleep(2)
    end, last = time.time() + b.args.boot_seconds, ""
    while time.time() < end:
        out = b.since(seq)
        if re.search(r"login: *$", out):
            return "back at the login prompt"
        if out == last and len(out) > 100:  # the boot log has stopped
            b.cli("send", "", "--newline", "cr")
            time.sleep(0.5)
            b.same(*b.exec(good), pattern, status, good)
            return f"{len(out)} bytes of boot log, then `{good}` worked"
        last = out
        time.sleep(1.5)
    raise Failed(f"no prompt after {b.args.boot_seconds} s; last output {short(last[-300:])}")


# ---- ESP32 reset ----

# The ROM's own boot report, e.g. `rst:0x1 (POWERON_RESET),boot:0x13 (SPI_FAST_FLASH_BOOT)`.
ROM_BOOT = r"boot:0x[0-9a-f]+ \(([^\r\n]*)"
DOWNLOAD = r"waiting for download"


def esp_reset(b, flag, want_download):
    seq = b.seq()
    code, _, err = b.cli("reset", flag)
    gone = "port went away" in err
    need(code == 0 or gone, f"`tether reset {flag}`: {err.strip()}")
    if gone:
        end = time.time() + 10
        while not b.device()["connected"]:
            need(time.time() < end, "the port did not come back within 10 s")
            time.sleep(0.1)
    out = b.wait_for(seq, DOWNLOAD if want_download else ROM_BOOT + r"[\r\n]", 3)
    boots = re.findall(ROM_BOOT, out)
    need(boots, f"no boot message from the ROM; printed {short(out)}")
    got_download = "DOWNLOAD" in boots[-1]
    need(got_download == want_download, f"wrong boot mode: {boots[-1]}")
    return len(boots), gone


def check_reset(b):
    if not b.args.reset:
        raise Skipped("not asked for (--reset uart|usb)")
    down = "--esp32-usb" if b.args.reset == "usb" else "--esp32"
    bad, extra, gone, n = [], 0, 0, 0
    for i in range(b.args.repeat):
        # Every state the lines can be left in, including "held in reset".
        dtr, rts = [(1, 1), (0, 0), (1, 0), (0, 1)][i % 4]
        for flag, download in ((down, True), ("--esp32-run", False)):
            n += 1
            if b.args.reset == "uart":
                b.cli("reset", "--seq", f"dtr={dtr}+rts={rts} wait=300")
            try:
                boots, went = esp_reset(b, flag, download)
                # Coming out of "held in reset" is a boot of its own.
                extra += boots > (2 if (dtr, rts) == (0, 1) else 1)
                gone += went
            except Failed as e:
                bad.append(f"{flag} from DTR={dtr} RTS={rts}: {e}")
    need(not bad, f"{len(bad)} of {n} went wrong; first: {bad[0] if bad else ''}")
    need(not extra, f"{extra} of {n} resets restarted the chip more than once")
    return f"{n} resets, each in the right mode" + (f"; port went away {gone} times" if gone else "")


def check_esptool(b):
    if not (b.args.reset and b.args.esptool):
        raise Skipped("not asked for (--reset with --esptool)")
    esp_reset(b, "--esp32-usb" if b.args.reset == "usb" else "--esp32", True)
    try:
        code, out, err = b.cli(
            "pty", "--lock", "--", *b.args.esptool.split(), "--port", "{}",
            "--before", "no_reset", "--after", "no_reset", "read_mac",
        )
    finally:
        esp_reset(b, "--esp32-run", False)
    mac = re.search(r"MAC: +(\S+)", out + err)
    need(code == 0 and mac, f"exit {code}: {short((out + err)[-400:], 400)}")
    return "esptool talked to the chip through `tether pty`"


CHECKS = [
    ("port opens", check_connect),
    ("resets into the right mode", check_reset),
    ("esptool through a virtual port", check_esptool),
    ("console is recognised", check_recognised),
    ("a command that works", check_command("good")),
    ("a command that fails", check_command("bad")),
    ("an unknown command", check_command("unknown")),
    ("same command many times", check_repeat),
    ("several clients at once", check_parallel),
    ("long output", check_long_output),
    ("long command line", check_long_command),
    ("slow command and timeout", check_timeout),
    ("`run` follows `cd`", check_cd),
    ("reboot", check_reboot),
]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--port", required=True)
    ap.add_argument("--kind", required=True, choices=KINDS)
    ap.add_argument("--baud", default="115200")
    ap.add_argument("--reset", choices=["uart", "usb"],
                    help="ESP32: try the resets, through a USB-serial chip (uart) or the chip's own USB port (usb)")
    ap.add_argument("--esptool", metavar="CMD", help="with --reset: how to run esptool, e.g. 'esptool'")
    ap.add_argument("--reboot", action="store_true", help="also reboot the board from its console")
    ap.add_argument("--boot-seconds", type=int, default=90)
    ap.add_argument("--repeat", type=int, default=20)
    ap.add_argument("--bin", help="directory with tether and tetherd (default: from PATH)")
    ap.add_argument("-o", "--output", help="also write the results to this Markdown file")
    args = ap.parse_args()

    rows = []
    with tempfile.TemporaryDirectory(prefix="tether-check-", dir="/tmp") as tmp:
        b = Board(args, tmp)
        try:
            version = b.cli("--version")[1].strip()
            for name, check in CHECKS:
                try:
                    result, remark = "ok", check(b) or ""
                except Skipped as e:
                    result, remark = "skipped", str(e)
                except (Failed, subprocess.TimeoutExpired, KeyError) as e:
                    result, remark = "FAILED", str(e) or repr(e)
                rows.append((name, result, remark))
                print(f"{result:8} {name}: {remark}", flush=True)
                if result == "FAILED" and check in (check_connect, check_recognised):
                    break
        finally:
            b.close()
    failed = sum(r == "FAILED" for _, r, _ in rows)
    print(f"\n{version}, {args.kind}: {failed} failed of {sum(r != 'skipped' for _, r, _ in rows)}")
    if args.output:
        cell = lambda t: t.replace("|", "\\|").replace("\n", " ")
        with open(args.output, "w") as f:
            f.write(f"# {args.kind} on {args.port}\n\n{version}, {args.baud} baud, {time.strftime('%Y-%m-%d')}\n\n"
                    "| Check | Result | Remark |\n|---|---|---|\n")
            f.writelines(f"| {n} | {r} | {cell(m)} |\n" for n, r, m in rows)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
