mod buffer;
#[path = "../../shared/config.rs"]
mod config;
mod conn;
mod console;
mod handlers;
#[path = "../../shared/ports.rs"]
mod ports;
mod pty;
mod serial;
mod session;
mod state;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use tokio::net::{TcpListener, UnixListener};

use crate::buffer::RingBuffer;
use crate::serial::{
    DataBits as SerialDataBits, FlowControl as SerialFlow, Parity as SerialParity, SerialConfig,
    SerialPort, StopBits as SerialStopBits,
};
use crate::session::SessionManager;
use crate::state::DaemonState;

/// Trailing footer for `tetherd --help`. Pattern matches `tether --help`:
/// EXAMPLES + LEARN MORE with absolute doc URLs so an operator (or AI
/// agent reading the help text) can follow up without leaving the CLI.
const HELP_FOOTER: &str = "\
EXAMPLES:
    tetherd                                      the boards in the config file
                                                 (`tether start` writes it and runs
                                                 this in the background)
    tetherd -D /dev/ttyUSB0                      single device, defaults
    tetherd -D /dev/ttyUSB0 --tcp                expose on tcp://0.0.0.0:5557
    tetherd -D /dev/ttyUSB0 --name board0        UDS at /tmp/tetherd-board0.sock
    tetherd \\
      -D 'board0=/dev/ttyUSB0' \\
      -D 'board1=/dev/ttyUSB1,baud=921600,parity=odd'
                                                 one daemon, two boards

-D SPEC FORMS (each `-D` flag):
    /dev/ttyUSB0                                 bare path, id from basename
    board0=/dev/ttyUSB0                          explicit id (recommended)
    board0=/dev/ttyUSB0,baud=921600,parity=odd   per-device inline overrides

    Accepted inline keys: baud, data-bits, parity, stop-bits, flow, usb.
    Anything omitted falls back to the global `--baud` / `--parity` / etc.

LEARN MORE:
    Operator + agent docs:
        https://github.com/hulryung/serial-tether/blob/main/docs/AGENT_USAGE.md
    Wire protocol spec (JSON-RPC 2.0 / NDJSON, error codes, stability):
        https://github.com/hulryung/serial-tether/blob/main/docs/PROTOCOL.md
    Source / issues:
        https://github.com/hulryung/serial-tether
";

#[derive(Debug, Parser)]
#[command(
    name = "tetherd",
    version,
    about = "tetherd — serial port daemon (multiplexes one device across many clients)",
    long_about = "tetherd — serial port daemon. Owns one or more serial ports and lets\n\
                  multiple clients (humans, scripts, AI agents) attach concurrently.\n\n\
                  Most setups need just one flag:\n  \
                  tetherd -D /dev/ttyUSB0                       single device, UDS only\n  \
                  tetherd -D /dev/ttyUSB0 --tcp                 expose over TCP too\n  \
                  tetherd -D 'board0=/dev/ttyUSB0' \\\n    \
                          -D 'board1=/dev/ttyUSB1,baud=9600'  multi-device, per-device baud\n\n\
                  Clients attach with `tether` (same package). See `tether --help`\n\
                  for the client surface.",
    after_long_help = HELP_FOOTER
)]
struct Args {
    /// Serial device(s) to manage; repeatable. Form: `[ID=]PATH[,KEY=VAL,...]`.
    ///
    /// Long form / examples:
    ///
    ///   `-D /dev/ttyUSB0` — bare path; the device id is derived from the
    ///   basename (stripping `tty.` / `cu.` prefixes — e.g. `ttyUSB0`).
    ///
    ///   `-D board0=/dev/ttyUSB0` — explicit id, recommended when running
    ///   >1 board so clients address them by friendly name.
    ///
    ///   `-D board0=/dev/ttyUSB0,baud=921600,parity=odd,data-bits=8,stop-bits=1,flow=none`
    ///   — per-device inline settings. Any setting omitted falls back to
    ///   the matching global flag (`--baud`, `--parity`, …).
    ///
    ///   `-D board0=/dev/ttyUSB0,pty` (or `pty=/path`) — also expose a virtual
    ///   serial port so a non-tether tool (minicom/screen/pyserial/a UART
    ///   flasher) can share this device. Bare `pty` links it at
    ///   `/tmp/tether-<id>.pty`; `pty=/path` uses your path. Bytes bridge both
    ///   ways and tether clients keep working concurrently. Note: a PTY has no
    ///   modem lines or real baud, so DTR/RTS auto-reset and mid-stream baud
    ///   changes are not forwarded (console sharing and out-of-band-reset
    ///   flashing work).
    ///
    ///   `-D board=/dev/ttyUSB0,shell=uboot,prompt='=> ',newline=cr` — console
    ///   personality. `shell=posix|uboot|nsh|none` (default posix): `uboot` makes
    ///   `exec`/`run` use CR-only framing (CRLF double-executes U-Boot's CLI)
    ///   and defaults `newline=cr`; `nsh` (NuttX) makes `exec` fit NSH's short
    ///   line limit and defaults `newline=cr`, `prompt='nsh> '`; `none` makes `exec` refuse (raw console —
    ///   use run/send/expect). `prompt=<regex>` becomes the default `-u` for
    ///   `run`/`sync`. `newline=lf|cr|crlf|none` sets the default line
    ///   terminator. These are reported in `tether list-devices`/`status`.
    ///   (Comma-delimited, so a `prompt=` regex must not contain a comma.)
    ///
    ///   `-D board=/dev/ttyUSB0,usb=10c4:ea60:0001` — use the adapter with this
    ///   USB vendor, product and serial number, whatever its port is called;
    ///   the path only decides between identical ones.
    ///
    /// Without any `-D`, the boards come from the config file (see `--config`).
    #[arg(
        short = 'D',
        long = "device",
        value_name = "[ID=]PATH[,KEY=VAL...]",
        help_heading = "Device(s)"
    )]
    devices: Vec<String>,

    /// Read the boards from this file [default: ~/.config/tether/config.toml].
    ///
    /// Only used without `-D`. Unlike with `-D`, a board that isn't plugged in
    /// yet is no error: it is opened when it appears.
    #[arg(long, value_name = "FILE", env = "TETHER_CONFIG", help_heading = "Device(s)")]
    config: Option<PathBuf>,

    /// Check the config file and exit.
    #[arg(long, conflicts_with = "devices", help_heading = "Device(s)")]
    check_config: bool,

    /// Baud rate fallback for devices without an inline `baud=` override.
    #[arg(short = 'b', long, default_value_t = 115200, help_heading = "Serial defaults")]
    baud: u32,

    /// Data bits: 5 / 6 / 7 / 8 (default 8).
    #[arg(
        long,
        default_value_t = 8,
        value_parser = clap::value_parser!(u8).range(5..=8),
        help_heading = "Serial defaults"
    )]
    data_bits: u8,

    /// Parity: none | odd | even (default none).
    #[arg(long, default_value = "none", help_heading = "Serial defaults")]
    parity: String,

    /// Stop bits: 1 or 2 (default 1).
    #[arg(
        long,
        default_value_t = 1,
        value_parser = clap::value_parser!(u8).range(1..=2),
        help_heading = "Serial defaults"
    )]
    stop_bits: u8,

    /// Flow control: none | software | hardware (default none).
    #[arg(long, default_value = "none", help_heading = "Serial defaults")]
    flow_control: String,

    /// Unix socket path. Default: /tmp/tetherd.sock (or /tmp/tetherd-<NAME>.sock with `--name`).
    #[arg(short = 's', long, help_heading = "Listeners")]
    socket: Option<PathBuf>,

    /// Tag this daemon; defaults UDS to /tmp/tetherd-<NAME>.sock for side-by-side daemons.
    ///
    /// Clients then reach this daemon with `tether --name <NAME> ...`.
    /// Ignored when `--socket` is given explicitly.
    #[arg(long, value_name = "NAME", help_heading = "Listeners")]
    name: Option<String>,

    /// Disable the UDS listener (TCP only — requires `--tcp`).
    #[arg(long, help_heading = "Listeners")]
    no_uds: bool,

    /// Also listen on TCP. Bare `--tcp` = 0.0.0.0:5557; `--tcp HOST:PORT` for an explicit bind.
    #[arg(
        long,
        value_name = "HOST:PORT",
        num_args = 0..=1,
        default_missing_value = "0.0.0.0:5557",
        help_heading = "Listeners"
    )]
    tcp: Option<String>,

    /// Auth token for TCP clients. If omitted with `--tcp`, a random token is generated and logged.
    #[arg(long, value_name = "TOKEN", help_heading = "TCP auth")]
    auth_token: Option<String>,

    /// Ring buffer capacity in bytes per device (default 65536).
    #[arg(long, default_value_t = 65536, help_heading = "Buffer")]
    buffer_capacity: usize,
}

fn random_token() -> String {
    // 128 bits, hex — uuid v4 is fine; we already depend on uuid.
    use uuid::Uuid;
    let u = Uuid::new_v4();
    u.simple().to_string()
}

/// Derive a friendly id for a serial device from its OS path. The path
/// basename strips any leading `/dev/` and dotted prefixes (`tty.`, `cu.`)
/// to give a short, stable name suitable as a `device_id`. Used when the
/// operator passes a bare path to `-D` instead of `name=path`.
fn derive_device_id(path: &str) -> String {
    let basename = std::path::Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    for prefix in ["tty.", "cu."] {
        if let Some(rest) = basename.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    basename
}

/// Parsed `-D` spec — id, OS path, and any per-device overrides for the
/// global `--baud` / `--parity` / etc. flags.
#[derive(Debug, Default)]
struct DeviceSpec {
    id: String,
    path: String,
    /// `usb=VID:PID[:SERIAL]`: which adapter, whatever its port is called.
    usb: Option<ports::UsbId>,
    /// From the config file: may be unplugged when the daemon starts.
    may_be_absent: bool,
    baud: Option<u32>,
    data_bits: Option<u8>,
    parity: Option<String>,
    stop_bits: Option<u8>,
    flow_control: Option<String>,
    /// `pty=<link>` exposes a virtual serial port for this device at `<link>`.
    /// `Some("")` (bare `pty`) means "use the default path" (`/tmp/tether-<id>.pty`).
    pty: Option<String>,
    /// Console personality: `shell=posix|uboot|nsh|none`, `prompt=<regex>`,
    /// `newline=lf|cr|crlf|none`. All optional; see `ConsolePersonality`.
    shell: Option<String>,
    prompt: Option<String>,
    newline: Option<String>,
}

/// Parse one `-D` argument. Forms:
///
///   `path`
///   `id=path`
///   `id=path,key=value,key=value,...`
///   `path,key=value,key=value,...`        (id derived from path)
///
/// Recognised keys: `baud`, `data-bits` (or `data_bits`), `parity`,
/// `stop-bits` (or `stop_bits`), `flow` (or `flow-control` / `flow_control`),
/// `pty`, and the console-personality keys `shell` (`posix`|`uboot`|`nsh`|`none`),
/// `prompt` (a `-u` regex for `run`/`sync`), and `newline`
/// (`lf`|`cr`|`crlf`|`none`).
///
/// Note: values are comma-delimited, so a `prompt=` regex must not contain a
/// literal comma.
fn parse_device_spec(s: &str) -> anyhow::Result<DeviceSpec> {
    let mut parts = s.split(',');
    let head = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty -D spec"))?;

    let (id, path) = if let Some((id, path)) = head.split_once('=') {
        if id.is_empty() {
            anyhow::bail!("empty id in -D spec {s:?}");
        }
        if path.is_empty() {
            anyhow::bail!("empty path in -D spec {s:?}");
        }
        (id.to_string(), path.to_string())
    } else {
        (derive_device_id(head), head.to_string())
    };

    let mut spec = DeviceSpec { id, path, ..Default::default() };
    for kv in parts {
        match kv.split_once('=') {
            Some((k, v)) => spec.set(k.trim(), Some(v))?,
            None => spec.set(kv.trim(), None)?,
        }
    }
    Ok(spec)
}

impl DeviceSpec {
    /// A device of the config file. Takes the same keys as an inline spec.
    fn from_entry(e: &config::DeviceEntry) -> anyhow::Result<Self> {
        let mut spec = DeviceSpec {
            id: e.id.clone(),
            path: e.port.clone(),
            may_be_absent: true,
            ..Default::default()
        };
        for (k, v) in &e.options {
            spec.set(k, v.as_deref()).with_context(|| format!("device {:?}", e.id))?;
        }
        Ok(spec)
    }

    /// Apply one setting. Without a value it is a bare flag, like `pty`.
    fn set(&mut self, key: &str, value: Option<&str>) -> anyhow::Result<()> {
        let spec = self;
        // `pty` may appear bare (no value) → default link path.
        if key == "pty" && value.is_none() {
            spec.pty = Some(String::new());
            return Ok(());
        }
        let v = value.ok_or_else(|| anyhow::anyhow!("expected key=value, got {key:?} in -D spec"))?;
        match key {
            "usb" => spec.usb = Some(v.parse().map_err(anyhow::Error::msg)?),
            "baud" => {
                spec.baud = Some(
                    v.parse()
                        .map_err(|_| anyhow::anyhow!("invalid baud {v:?} in -D spec"))?,
                );
            }
            "data-bits" | "data_bits" => {
                spec.data_bits = Some(
                    v.parse()
                        .map_err(|_| anyhow::anyhow!("invalid data-bits {v:?}"))?,
                );
            }
            "parity" => spec.parity = Some(v.to_string()),
            "stop-bits" | "stop_bits" => {
                spec.stop_bits = Some(
                    v.parse()
                        .map_err(|_| anyhow::anyhow!("invalid stop-bits {v:?}"))?,
                );
            }
            "flow" | "flow-control" | "flow_control" => {
                spec.flow_control = Some(v.to_string());
            }
            "pty" | "pty-link" => spec.pty = Some(v.to_string()),
            "shell" => {
                let v = v.trim();
                if !matches!(v, "posix" | "uboot" | "nsh" | "none") {
                    anyhow::bail!(
                        "invalid shell {v:?} in -D spec (want posix|uboot|nsh|none)"
                    );
                }
                spec.shell = Some(v.to_string());
            }
            "prompt" => {
                if v.is_empty() {
                    anyhow::bail!("empty prompt for device {:?}", spec.id);
                }
                spec.prompt = Some(v.to_string());
            }
            "newline" | "eol" => {
                let v = v.trim();
                if !matches!(v, "lf" | "cr" | "crlf" | "none") {
                    anyhow::bail!(
                        "invalid newline {v:?} in -D spec (want lf|cr|crlf|none)"
                    );
                }
                spec.newline = Some(v.to_string());
            }
            other => anyhow::bail!("unknown key {other:?} for device {:?}", spec.id),
        }
        Ok(())
    }
}

/// Resolve the effective UDS socket path, given the (optional) explicit
/// `--socket` and (optional) `--name`. The two are layered:
///   1. `--socket PATH` always wins (most specific).
///   2. `--name NAME` → `/tmp/tetherd-<NAME>.sock` (multi-daemon convention).
///   3. Neither → `/tmp/tetherd.sock` (the historical default).
fn resolve_socket(socket: Option<&PathBuf>, name: Option<&str>) -> PathBuf {
    if let Some(p) = socket {
        return p.clone();
    }
    if let Some(n) = name {
        return PathBuf::from(format!("/tmp/tetherd-{n}.sock"));
    }
    PathBuf::from("/tmp/tetherd.sock")
}

/// Print a human-friendly startup banner to stderr summarising what the
/// daemon is listening on and how to reach it.
fn print_banner(
    args: &Args,
    devices: &std::collections::HashMap<String, Arc<crate::state::Device>>,
    default_device: &str,
    socket_path: &Path,
    tcp_addr: Option<SocketAddr>,
    auth_token: Option<&str>,
) {
    eprintln!();
    eprintln!("Serial Tether {}", env!("CARGO_PKG_VERSION"));
    if devices.len() == 1 {
        // Single-device daemon: keep the v0.7 one-line banner shape.
        let dev = devices.values().next().expect("present");
        let cfg = dev.config.lock().clone();
        eprintln!("  device     {} @ {} baud", cfg.path, cfg.baud);
        eprintln!(
            "  framing    {}{}{} flow={}",
            cfg.data_bits.as_u8(),
            match cfg.parity.as_str().chars().next() {
                Some('n') => 'N',
                Some('o') => 'O',
                Some('e') => 'E',
                _ => '?',
            },
            cfg.stop_bits.as_u8(),
            cfg.flow_control.as_str(),
        );
    } else {
        eprintln!("  devices");
        // Stable order: default first, then alphabetical.
        let mut ids: Vec<&String> = devices.keys().collect();
        ids.sort();
        ids.sort_by_key(|id| (id.as_str() != default_device, id.as_str().to_string()));
        for id in ids {
            let dev = &devices[id];
            let cfg = dev.config.lock().clone();
            let parity_letter = match cfg.parity.as_str().chars().next() {
                Some('n') => 'N',
                Some('o') => 'O',
                Some('e') => 'E',
                _ => '?',
            };
            let marker = if id == default_device { " (default)" } else { "" };
            eprintln!(
                "    {:10} {} @ {} baud  {}{}{} flow={}{}",
                id,
                cfg.path,
                cfg.baud,
                cfg.data_bits.as_u8(),
                parity_letter,
                cfg.stop_bits.as_u8(),
                cfg.flow_control.as_str(),
                marker,
            );
        }
    }
    eprintln!("  buffer     {} KiB", args.buffer_capacity / 1024);
    if let Some(tok) = auth_token {
        eprintln!("  auth       {tok}");
        eprintln!("             (clients: --auth-token {tok}  or  TETHER_AUTH_TOKEN={tok})");
    }
    eprintln!();
    eprintln!("Listening:");
    if !args.no_uds {
        if let Some(n) = &args.name {
            eprintln!("  unix       {}    (name: {n})", socket_path.display());
        } else {
            eprintln!("  unix       {}", socket_path.display());
        }
    }
    if let Some(bind) = tcp_addr {
        eprintln!("  tcp        {bind}    (auth required)");
        let reachable = enumerate_reachable_ips(bind);
        if !reachable.is_empty() {
            eprintln!("               reachable as:");
            for (ip, label) in reachable {
                let port = bind.port();
                if let Some(name) = label {
                    eprintln!("                 tcp://{ip}:{port:<5}  ({name})");
                } else {
                    eprintln!("                 tcp://{ip}:{port}");
                }
            }
        }
    }
    eprintln!();
    let example_target = match tcp_addr {
        Some(_) => format!(
            "TETHER_AUTH_TOKEN={} tether -s tcp://<host>:{}",
            auth_token.unwrap_or("..."),
            tcp_addr.unwrap().port()
        ),
        None => match &args.name {
            Some(n) => format!("tether --name {n}"),
            None => "tether".to_string(),
        },
    };
    eprintln!("  try:       {example_target} status");
    eprintln!();
}

/// For a given listening socket, return the set of IPs a client could
/// actually reach the daemon on. Wildcard binds (0.0.0.0 / ::) are expanded
/// into every up, non-link-local interface address; specific binds return
/// just that address.
fn enumerate_reachable_ips(bind: SocketAddr) -> Vec<(IpAddr, Option<String>)> {
    let want_v4 = bind.is_ipv4();
    let is_wildcard = bind.ip().is_unspecified();

    if !is_wildcard {
        return vec![(bind.ip(), None)];
    }

    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return vec![(bind.ip(), None)];
    };

    let mut out: Vec<(IpAddr, Option<String>)> = Vec::new();
    let mut loopback: Vec<(IpAddr, Option<String>)> = Vec::new();
    for iface in ifaces {
        let ip = iface.ip();
        if want_v4 && !ip.is_ipv4() {
            continue;
        }
        if !want_v4 && !ip.is_ipv6() {
            continue;
        }
        // Skip IPv6 link-local — they need a zone id and aren't useful here.
        if let IpAddr::V6(v6) = ip {
            let seg = v6.segments()[0];
            if seg & 0xffc0 == 0xfe80 {
                continue;
            }
        }
        let entry = (ip, Some(iface.name.clone()));
        if ip.is_loopback() {
            loopback.push(entry);
        } else {
            out.push(entry);
        }
    }
    // Loopback first, then routable addresses.
    loopback.extend(out);
    loopback
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let mut args = Args::parse();

    // Parse every -D spec, or else the config file. The first becomes the
    // default device.
    let specs: Vec<DeviceSpec> = if args.devices.is_empty() {
        let path = args.config.clone().or_else(config::default_path);
        let path = path.filter(|p| args.config.is_some() || p.exists()).ok_or_else(|| {
            anyhow::anyhow!(
                "which serial port? Give one with -D /dev/ttyUSB0, or set your boards up once \
                 with `tether start`"
            )
        })?;
        let c = config::Config::load(&path).map_err(anyhow::Error::msg)?;
        if c.devices.is_empty() {
            anyhow::bail!("{} has no [device.NAME]", path.display());
        }
        args.baud = c.baud.unwrap_or(args.baud);
        args.buffer_capacity = c.buffer_capacity.unwrap_or(args.buffer_capacity);
        if args.tcp.is_none() {
            args.tcp = c.tcp;
        }
        if args.tcp.is_some() && args.auth_token.is_none() {
            args.auth_token = c.auth_token;
        }
        c.devices.iter().map(DeviceSpec::from_entry).collect::<Result<_>>()?
    } else {
        args.devices.iter().map(|s| parse_device_spec(s)).collect::<Result<_>>()?
    };

    if args.no_uds && args.tcp.is_none() {
        anyhow::bail!("--no-uds requires --tcp; otherwise the daemon has no listener");
    }

    let socket_path = resolve_socket(args.socket.as_ref(), args.name.as_deref());
    // Before touching any port: taking over a live daemon's socket would cut it
    // off from new clients while it keeps the port.
    if !args.no_uds && !args.check_config && std::os::unix::net::UnixStream::connect(&socket_path).is_ok() {
        anyhow::bail!(
            "another tetherd is already listening on {}. Use it with `tether`, stop it first, \
             or give this one its own --name",
            socket_path.display()
        );
    }

    // Global defaults — applied to any device whose -D spec didn't override.
    let g_data_bits = SerialDataBits::from_u8(args.data_bits)
        .ok_or_else(|| anyhow::anyhow!("invalid --data-bits {}", args.data_bits))?;
    let g_parity = SerialParity::parse(&args.parity)
        .ok_or_else(|| anyhow::anyhow!("invalid --parity {:?}", args.parity))?;
    let g_stop_bits = SerialStopBits::from_u8(args.stop_bits)
        .ok_or_else(|| anyhow::anyhow!("invalid --stop-bits {}", args.stop_bits))?;
    let g_flow = SerialFlow::parse(&args.flow_control)
        .ok_or_else(|| anyhow::anyhow!("invalid --flow-control {:?}", args.flow_control))?;

    {
        // Reject duplicate ids early — easy mistake when mixing implicit and
        // explicit forms.
        let mut seen = std::collections::HashSet::new();
        for s in &specs {
            if !seen.insert(&s.id) {
                anyhow::bail!(
                    "duplicate device id {:?} — use `id=path` form to disambiguate",
                    s.id
                );
            }
        }
    }
    let default_device_id = specs[0].id.clone();

    let mut devices_map: std::collections::HashMap<String, Arc<crate::state::Device>> =
        std::collections::HashMap::new();
    let mut serial_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let boards = Arc::new(serial::Boards::default());

    for spec in specs {
        let data_bits = match spec.data_bits {
            Some(n) => SerialDataBits::from_u8(n).ok_or_else(|| {
                anyhow::anyhow!("invalid data-bits {n} in -D {:?}", spec.id)
            })?,
            None => g_data_bits,
        };
        let parity = match &spec.parity {
            Some(s) => SerialParity::parse(s)
                .ok_or_else(|| anyhow::anyhow!("invalid parity {s:?} in -D {:?}", spec.id))?,
            None => g_parity,
        };
        let stop_bits = match spec.stop_bits {
            Some(n) => SerialStopBits::from_u8(n).ok_or_else(|| {
                anyhow::anyhow!("invalid stop-bits {n} in -D {:?}", spec.id)
            })?,
            None => g_stop_bits,
        };
        let flow_control = match &spec.flow_control {
            Some(s) => SerialFlow::parse(s)
                .ok_or_else(|| anyhow::anyhow!("invalid flow {s:?} in -D {:?}", spec.id))?,
            None => g_flow,
        };
        let mut cfg = SerialConfig {
            path: spec.path.clone(),
            baud: spec.baud.unwrap_or(args.baud),
            data_bits,
            parity,
            stop_bits,
            flow_control,
        };
        if args.check_config {
            continue;
        }
        let target = ports::Target {
            path: spec.path.clone(),
            usb: spec.usb.clone(),
            pinned: spec.usb.is_some(),
        };
        let locator = serial::Locator::new(&spec.id, target, boards.clone(), ports::usb_ports);

        // Fail fast on this device's open before starting the others.
        if !spec.may_be_absent {
            cfg.path = locator.find().with_context(|| format!("device {:?}", spec.id))?;
            let port = SerialPort::open(&cfg)
                .await
                .with_context(|| format!("opening serial {} for device {:?}", spec.path, spec.id))?;
            drop(port);
        }
        let cfg_shared = Arc::new(parking_lot::Mutex::new(cfg));

        let buffer = RingBuffer::new(args.buffer_capacity);
        let device_state = Arc::new(parking_lot::Mutex::new(
            crate::state::DeviceState::new_disconnected(),
        ));
        let force_reconnect = Arc::new(tokio::sync::Notify::new());
        let reconnected = Arc::new(tokio::sync::Notify::new());
        let (events_tx, _) =
            tokio::sync::broadcast::channel::<crate::state::DeviceEvent>(32);
        let (writer, serial_control, task) = serial::spawn(
            locator,
            cfg_shared.clone(),
            buffer.clone(),
            device_state.clone(),
            force_reconnect.clone(),
            reconnected.clone(),
            events_tx.clone(),
        );
        serial_tasks.push(task);

        // Console personality. `uboot` forces a CR-only line terminator (its
        // CLI runs a command per CR and repeats the last command on a bare LF,
        // so CRLF double-executes) unless the operator overrode `newline`.
        // `nsh` gets NuttX's stock prompt and CR on the same terms.
        let shell = spec.shell.clone().unwrap_or_else(|| "posix".into());
        let newline = spec.newline.clone().or_else(|| {
            if matches!(shell.as_str(), "uboot" | "nsh") {
                Some("cr".into())
            } else {
                None
            }
        });
        let prompt = spec
            .prompt
            .clone()
            .or_else(|| (shell == "nsh").then(|| "nsh> ".into()));
        let console = crate::state::ConsolePersonality {
            shell,
            shell_configured: spec.shell.is_some(),
            prompt,
            newline,
        };

        let device = Arc::new(crate::state::Device {
            id: spec.id.clone(),
            buffer,
            writer,
            serial_control,
            config: cfg_shared,
            state: device_state,
            force_reconnect,
            reconnected,
            events: events_tx,
            lock: Arc::new(crate::state::WriterLock::default()),
            console,
            last_seen_console: Default::default(),
        });

        // Optional virtual serial port (PTY) so non-tether tools can share
        // this device. A failure here is non-fatal — the daemon keeps serving.
        if let Some(pty_link) = &spec.pty {
            let link = if pty_link.is_empty() {
                pty::default_link(&spec.id)
            } else {
                pty_link.clone()
            };
            match pty::spawn_pty_bridge(
                spec.id.clone(),
                link.clone(),
                device.buffer.clone(),
                device.writer.clone(),
                device.lock.clone(),
            ) {
                Ok(()) => println!("virtual port: {} -> {}", spec.id, link),
                Err(e) => tracing::warn!(
                    device = %spec.id, error = %e,
                    "could not start virtual pty; continuing without it"
                ),
            }
        }

        devices_map.insert(spec.id.clone(), device);
    }
    let _serial_tasks = serial_tasks;
    if args.check_config {
        return Ok(());
    }

    // Resolve the auth token. Generate one if --tcp is enabled without --auth-token.
    let auth_token: Option<Arc<String>> = if args.tcp.is_some() {
        let token = args
            .auth_token
            .clone()
            .unwrap_or_else(random_token);
        Some(Arc::new(token))
    } else if args.auth_token.is_some() {
        // No --tcp but token given — accept it (allows pre-generation), but warn.
        tracing::warn!("--auth-token has no effect without --tcp");
        None
    } else {
        None
    };

    let state = DaemonState {
        devices: Arc::new(devices_map),
        default_device: default_device_id,
        sessions: Arc::new(SessionManager::new()),
        auth_token: auth_token.clone(),
    };

    let mut listener_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let mut tcp_bound: Option<SocketAddr> = None;

    // UDS listener.
    if !args.no_uds {
        if socket_path.exists() {
            std::fs::remove_file(&socket_path)
                .with_context(|| format!("remove existing socket {:?}", socket_path))?;
        }
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("bind {:?}", socket_path))?;
        tracing::debug!(socket=?socket_path, "UDS listener bound");
        let state_uds = state.clone();
        listener_tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _peer)) => {
                        let state = state_uds.clone();
                        tokio::spawn(async move {
                            if let Err(e) = conn::handle(stream, state, false).await {
                                tracing::warn!(error=%e, "UDS connection ended");
                            }
                        });
                    }
                    Err(e) => {
                        // accept() can fail transiently (EMFILE/ENFILE under fd
                        // pressure, ECONNABORTED from a peer that reset before
                        // the handshake completed, ...) without the listener
                        // itself being broken. Treating any single failure as
                        // fatal used to tear down the whole daemon — including
                        // every live session — with no crash report, just a
                        // clean exit. Log and keep accepting instead; the brief
                        // sleep avoids a tight spin loop if the condition is
                        // sustained (e.g. fds stay exhausted).
                        tracing::error!(error=%e, "UDS accept error; continuing");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }));
    }

    // TCP listener.
    if let Some(addr) = args.tcp.clone() {
        let listener = TcpListener::bind(&addr)
            .await
            .with_context(|| format!("bind tcp:{addr}"))?;
        let local = listener.local_addr().ok();
        tcp_bound = local;
        tracing::debug!(addr=%addr, "TCP listener bound");
        let state_tcp = state.clone();
        listener_tasks.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, peer)) => {
                        // disable nagling for low-latency RPC
                        let _ = stream.set_nodelay(true);
                        let state = state_tcp.clone();
                        tokio::spawn(async move {
                            if let Err(e) = conn::handle(stream, state, true).await {
                                tracing::warn!(error=%e, peer=%peer, "TCP connection ended");
                            }
                        });
                    }
                    Err(e) => {
                        // Same rationale as the UDS listener above: don't let a
                        // transient accept() error kill the daemon.
                        tracing::error!(error=%e, "TCP accept error; continuing");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }));
    }

    if listener_tasks.is_empty() {
        anyhow::bail!("no listener configured");
    }

    // Human-friendly summary to stderr.
    print_banner(
        &args,
        &state.devices,
        &state.default_device,
        &socket_path,
        tcp_bound,
        auth_token.as_deref().map(String::as_str),
    );

    // Listener tasks now loop forever (accept errors are logged and
    // retried, never fatal — see above), so this simply blocks main() for
    // the life of the process; it returns only if a listener task panics.
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("SIGTERM handler")?;
    tokio::select! {
        _ = async { for h in listener_tasks { let _ = h.await; } } => {}
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    if !args.no_uds {
        let _ = std::fs::remove_file(&socket_path);
    }
    Ok(())
}
