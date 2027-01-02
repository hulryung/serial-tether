# Testing on a real board

How to find out whether `tether` works with your board, and what has been tried
so far. One script does most of it:

```sh
python3 tools/board_check.py --port /dev/cu.usbserial-0001 --kind linux --bin target/release
```

It starts its own `tetherd`, so first stop anything that has the port open. The
commands it sends only read: nothing is written to flash or to a file system.
Only `--reset` and `--reboot` restart the board. Add `-o result.md` to keep the
results. Without `--bin` it uses the installed `tether`.

## What has been tried

| Console | Real board | Real software, emulated board | Simulated only |
|---|---|---|---|
| NuttX (NSH) | NUCLEO-G431RB, NuttX 13.1.1 | `sim:nsh` 12.12 | |
| U-Boot | TOPST AI M.2, 2022.01 (by hand, before 0.13) | 2025.10 in QEMU | |
| Linux, BusyBox `ash` | | kernel 6.8 in QEMU, with login | |
| Linux, `bash` | | `bash` on a PTY, Raspberry Pi style prompt | |
| ESP-IDF console | | | yes |
| Zephyr shell | | | yes |
| ESP32 reset | | | line changes and timing equal to esptool 5.7 |

An emulated board has no UART: baud rates, lost bytes, USB adapters and the
DTR/RTS wiring can only be tried on a real one.

## Linux

1. Connect the board's serial console and log in: `tether /dev/cu.…`, then quit
   with Ctrl-A Q. The login stays.
2. `tools/board_check.py --port … --kind linux`
3. With `--reboot` if the board may restart. It then ends at the login prompt.

## U-Boot

1. Restart the board and press a key to stop autoboot, so that it is at `=> `.
2. `tools/board_check.py --port … --kind uboot --reboot`. After its `reset` the
   board boots again; if autoboot goes on to Linux, the last check fails. Leave
   `--reboot` out then.

## ESP32

Use firmware with a console: ESP-IDF's `examples/system/console/basic`. Flashing
it replaces what is on the board.

| Port | Chips | Option |
|---|---|---|
| USB-serial chip (CP210x, CH34x, FTDI) | ESP32, and the "UART" port of newer boards | `--reset uart` |
| The chip's own USB port | C3, S3, C6, H2, … | `--reset usb` |

```sh
tools/board_check.py --port … --kind esp-idf --reset uart --esptool esptool
```

This resets the chip 40 times, half into download mode, starting from every state
of DTR and RTS, and reads from the ROM's boot message which mode it came up in.
`--esptool` also reads the chip's MAC address through `tether pty`.

Look out for:

- **The typed command showing up in the output of `exec`.** The ESP-IDF console
  redraws its line while you type. Whether `exec` copes is not known yet.
- **CP2102C adapters (USB id `10c4:ea64`).** Since version 5 esptool leaves DTR
  asserted after entering download mode on these, because releasing it can reset
  the chip. `tether reset --esp32` does release it.
- **No boot message on the chip's own USB port.** The port disappears during a
  reset, so the message can be lost. Then check with `--esptool` instead.
- **A 26 MHz crystal (ESP32-C2).** The ROM prints at 74880 baud: `--baud 74880`
  for the reset checks.

## Zephyr

Flash `samples/subsys/shell/shell_module`, then
`tools/board_check.py --port … --kind zephyr`.

Zephyr redraws its prompt whenever it logs something. If that happens while a
command is being typed, `exec` may return before the output. Repeat the check
with an application that logs several times a second.

## NuttX

`tools/board_check.py --port … --kind nsh`

## By hand, on any board

- **Unplug and replug the USB cable** while `tether` is open. Output should
  carry on by itself, and `tether status` say that the port is connected.
- **Power-cycle the board.** The boot log should appear from its first line.
- **Flow control.** Needs an adapter with CTS wired: with `flow=hardware` and the
  board not reading, `tether send` must give up after a few seconds while output
  keeps coming.
