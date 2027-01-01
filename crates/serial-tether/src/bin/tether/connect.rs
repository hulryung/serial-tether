//! Finding, starting and dialling the daemon, and the interactive pickers.

use std::io::IsTerminal;

use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio_util::codec::Framed;

use tether_protocol::message::{ResponsePayload, RpcId};
use tether_protocol::{HelloParams, Message, NdjsonCodec, Request};

use crate::cli::{Cli, Cmd, AGENTS_GUIDE};
use crate::commands::run_with_stream;
use crate::rpc::{call, CliError};

/// Parse `-s` value into a connection target. Recognized forms:
///   /path/to/sock       → UDS
///   tcp://host:port     → TCP
///   tcp:host:port       → TCP
pub fn endpoint_kind(s: &str) -> Endpoint<'_> {
    if let Some(addr) = s.strip_prefix("tcp://") {
        Endpoint::Tcp(addr)
    } else if let Some(addr) = s.strip_prefix("tcp:") {
        Endpoint::Tcp(addr)
    } else {
        Endpoint::Uds(s)
    }
}

pub enum Endpoint<'a> {
    Uds(&'a str),
    Tcp(&'a str),
}

/// A serial port the convenience picker can offer.
pub struct PortChoice {
    pub path: String,
    pub label: String,
}

/// Discover USB serial ports worth offering in the auto-start picker.
///
/// Filters the raw `available_ports()` list down to real USB serial adapters
/// (drops virtual junk like `*-Bluetooth-Incoming-Port` / `*.debug-console`).
/// On macOS each device shows up twice — `/dev/cu.*` (call-out, the right node
/// to open) and `/dev/tty.*` (dial-in) — so the dial-in duplicates are dropped.
/// The `tty.` test is the macOS dial-in pattern (note the dot); Linux nodes
/// like `/dev/ttyUSB0` have no dot and are kept.
pub fn discover_usb_ports() -> Vec<PortChoice> {
    let ports = match tokio_serial::available_ports() {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    select_port_choices(ports.into_iter().map(|p| {
        let desc = match &p.port_type {
            tokio_serial::SerialPortType::UsbPort(info) => Some(
                info.product
                    .clone()
                    .or_else(|| info.manufacturer.clone())
                    .unwrap_or_default(),
            ),
            _ => None, // not USB → desc None signals "skip"
        };
        (p.port_name, desc)
    }))
}

/// Pure filtering/labeling rule behind [`discover_usb_ports`], split out so it
/// can be unit-tested without real hardware. Input is `(path, usb_desc)` where
/// `usb_desc` is `Some` only for USB serial adapters. Keeps USB ports, drops
/// macOS dial-in duplicates (`/dev/tty.*`, note the dot — Linux `/dev/ttyUSB0`
/// has none and is kept), and builds a display label.
pub fn select_port_choices<I>(ports: I) -> Vec<PortChoice>
where
    I: IntoIterator<Item = (String, Option<String>)>,
{
    ports
        .into_iter()
        .filter_map(|(path, desc)| {
            let desc = desc?; // None → not USB → skip
            if path.starts_with("/dev/tty.") {
                return None;
            }
            let label = if desc.is_empty() {
                path.clone()
            } else {
                format!("{path}  ({desc})")
            };
            Some(PortChoice { path, label })
        })
        .collect()
}

/// Print a numbered menu to stderr and read a 1-based choice from stdin.
/// Returns the selected index, or `None` when not interactive, on EOF, or on an
/// invalid/blank-with-no-default entry. Pressing Enter selects the first item.
pub fn pick_index(title: &str, labels: &[String], interactive: bool) -> Option<usize> {
    use std::io::Write as _;
    if labels.is_empty() || !interactive {
        return None;
    }
    let mut err = std::io::stderr();
    let _ = writeln!(err, "{title}");
    for (i, l) in labels.iter().enumerate() {
        let _ = writeln!(err, "  {}) {l}", i + 1);
    }
    let _ = write!(err, "Select [1-{}] (Enter=1): ", labels.len());
    let _ = err.flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).ok()? == 0 {
        return None;
    }
    let s = line.trim();
    if s.is_empty() {
        return Some(0);
    }
    match s.parse::<usize>() {
        Ok(n) if (1..=labels.len()).contains(&n) => Some(n - 1),
        _ => {
            let _ = writeln!(err, "tether: invalid selection — aborting.");
            None
        }
    }
}

/// Whether `TETHER_NONINTERACTIVE` is set to a truthy value. Read manually
/// (not via clap's `env`) so the natural `TETHER_NONINTERACTIVE=1` works —
/// clap's bool-from-env only accepts `true`/`false`.
pub fn env_forces_noninteractive() -> bool {
    match std::env::var("TETHER_NONINTERACTIVE") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !matches!(v.as_str(), "" | "0" | "false" | "no" | "off")
        }
        Err(_) => false,
    }
}

/// True when it's safe to show an interactive prompt: stdin and stderr are both
/// a terminal AND the caller hasn't opted out (`--no-interactive` /
/// `TETHER_NONINTERACTIVE`). Scripts, pipes, and agents stay non-prompting.
pub fn interactive_allowed(no_interactive: bool) -> bool {
    !no_interactive
        && !env_forces_noninteractive()
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
}

/// Quick liveness probe: can we open the daemon's UDS? A stale socket file
/// (crashed daemon) refuses the connection and reports `false`.
pub async fn uds_daemon_alive(path: &str) -> bool {
    UnixStream::connect(path).await.is_ok()
}

/// Convenience picker for a daemon that manages more than one device when the
/// user didn't pass `-d`. Interactive terminals get a menu; everything else
/// returns `None` so the per-command `AmbiguousDevice` error still fires (and
/// scripts keep working). A single-device daemon also returns `None` — the
/// daemon auto-selects the only device server-side.
pub async fn maybe_pick_device<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    interactive: bool,
) -> Result<Option<String>, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !interactive {
        return Ok(None);
    }
    let v = call(framed, next_id, "list_devices", json!({})).await?;
    let devices = v
        .get("devices")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    if devices.len() <= 1 {
        return Ok(None);
    }
    let labels: Vec<String> = devices
        .iter()
        .map(|d| {
            let id = d.get("id").and_then(|s| s.as_str()).unwrap_or("?");
            let path = d.get("path").and_then(|s| s.as_str()).unwrap_or("");
            let connected = d.get("connected").and_then(|b| b.as_bool()).unwrap_or(false);
            let mark = if connected { "" } else { "  (disconnected)" };
            format!("{id}  [{path}]{mark}")
        })
        .collect();
    match pick_index(
        "tether: this daemon manages several devices. Pick one:",
        &labels,
        interactive,
    ) {
        Some(i) => Ok(devices[i].get("id").and_then(|s| s.as_str()).map(String::from)),
        None => Ok(None),
    }
}

pub async fn run(mut cli: Cli) -> Result<(), CliError> {
    // `tether agents` is pure local output — no daemon, no device. Handle it
    // before any connection logic so an agent can read it with nothing set up.
    if matches!(cli.cmd, Some(Cmd::Agents)) {
        print!("{AGENTS_GUIDE}");
        return Ok(());
    }

    // Whether the user pinned an endpoint. When they didn't (bare `tether`),
    // we may auto-start a session daemon below instead of erroring out.
    let explicit_endpoint = cli.socket.is_some() || cli.name.is_some();

    // Resolve --socket vs --name vs default into a single canonical endpoint
    // string, then keep using cli.socket as the source of truth (so
    // standalone mode can still rewrite it after spawning the daemon).
    let resolved = match (&cli.socket, &cli.name) {
        (Some(s), _) => s.clone(),
        (None, Some(n)) => format!("/tmp/tetherd-{n}.sock"),
        (None, None) => "/tmp/tetherd.sock".to_string(),
    };
    cli.socket = Some(resolved);

    // Convenience: bare `tether` (default endpoint, no device pinned) with no
    // daemon running. Instead of erroring, pick a serial port interactively and
    // fall through to standalone mode — an ephemeral daemon that lives only for
    // this session, like `tio /dev/ttyUSB0`. Only fires in an interactive
    // terminal; scripts/pipes keep the original "no daemon" error so automation
    // isn't surprised by a prompt.
    let interactive = interactive_allowed(cli.no_interactive);
    if !explicit_endpoint && cli.device.is_none() && cli.device_id.is_none() && interactive {
        if let Endpoint::Uds(path) = endpoint_kind(cli.socket.as_deref().unwrap()) {
            if !uds_daemon_alive(path).await {
                let ports = discover_usb_ports();
                match ports.len() {
                    0 => {
                        return Err(CliError::Connection(
                            "tether: no USB serial ports found. Plug one in, or name it explicitly:\n  \
                             tether /dev/<port>            (one-off session)\n  \
                             tetherd -D /dev/<port> -b ...  (long-lived daemon)"
                                .into(),
                        ));
                    }
                    1 => {
                        eprintln!(
                            "tether: no daemon running — opening {} for this session.",
                            ports[0].path
                        );
                        cli.device = Some(ports[0].path.clone());
                    }
                    _ => {
                        let labels: Vec<String> = ports.iter().map(|p| p.label.clone()).collect();
                        match pick_index(
                            "tether: no daemon running. Pick a serial port to open (this session only):",
                            &labels,
                            interactive,
                        ) {
                            Some(i) => {
                                eprintln!("tether: opening {} for this session.", ports[i].path);
                                cli.device = Some(ports[i].path.clone());
                            }
                            None => {
                                return Err(CliError::Connection(
                                    "tether: several serial ports found — pick one explicitly:\n  \
                                     tether /dev/<port> ..."
                                        .into(),
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    // If the user (or AI agent) asked for standalone mode but a daemon is
    // already managing this exact device path, attach to that daemon as a
    // client instead of spawning a new one. Avoids the "two processes both
    // open /dev/ttyUSB0" failure where the existing user's session gets
    // garbled or kicked.
    if let Some(device) = cli.device.as_deref() {
        if let Some(found) = find_daemon_managing_device(device).await {
            eprintln!(
                "tether: device {device} is already managed by daemon at {} (id: {})",
                found.socket, found.device_id
            );
            eprintln!(
                "tether: attaching as a client — no new daemon spawned, the existing session keeps running."
            );
            cli.socket = Some(found.socket);
            if cli.device_id.is_none() {
                cli.device_id = Some(found.device_id);
            }
            cli.device = None;
        }
    }

    // Standalone mode: spawn our own tetherd, then continue as a normal
    // client against its ephemeral UDS. The guard kills the child when
    // we exit, regardless of how (clean exit, error, panic).
    let _daemon_guard = if let Some(device) = cli.device.clone() {
        if matches!(endpoint_kind(cli.socket.as_deref().unwrap()), Endpoint::Tcp(_)) {
            return Err(CliError::Connection(
                "tether: -D and -s tcp://... are mutually exclusive (standalone mode is local UDS only)".into(),
            ));
        }
        Some(spawn_embedded_daemon(&device, cli.baud, &mut cli).await?)
    } else {
        None
    };

    match endpoint_kind(cli.socket.as_deref().unwrap()) {
        Endpoint::Uds(path) => {
            let stream = UnixStream::connect(path)
                .await
                .map_err(|e| make_uds_connect_error(path, e))?;
            let framed = Framed::new(stream, NdjsonCodec::new());
            run_with_stream(framed, cli).await
        }
        Endpoint::Tcp(addr) => {
            let stream = TcpStream::connect(addr)
                .await
                .map_err(|e| make_tcp_connect_error(addr, e))?;
            let _ = stream.set_nodelay(true);
            let framed = Framed::new(stream, NdjsonCodec::new());
            run_with_stream(framed, cli).await
        }
    }
}

/// Result of `find_daemon_managing_device`: the socket of an existing
/// daemon plus the daemon-side device id matching the requested OS path.
#[derive(Debug)]
pub struct ExistingDaemon {
    pub socket: String,
    pub device_id: String,
}

/// Scan local UDS sockets and return the daemon that already manages the
/// given OS device path, if any. Used to short-circuit standalone-mode
/// (`-D <PATH>`) when a long-lived `tetherd` is already running for that
/// device — spawning a second daemon there would have both processes
/// fighting for the port, garbling the existing user's session.
///
/// Implementation:
///   - Glob `/tmp/tetherd*.sock`.
///   - Probe each in parallel: `hello` then `list_devices`, ≤300ms each.
///   - Match by exact `device.path` string. Stale sockets / dead daemons
///     just time out and get skipped.
///
/// TCP daemons are out of scope on purpose — they require an explicit
/// `-s tcp://...`, the user / agent isn't going to surprise themselves
/// with one.
pub async fn find_daemon_managing_device(target: &str) -> Option<ExistingDaemon> {
    use futures::future::join_all;

    let entries = match std::fs::read_dir("/tmp") {
        Ok(e) => e,
        Err(_) => return None,
    };
    let candidates: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            name.starts_with("tetherd") && name.ends_with(".sock")
        })
        .collect();

    if candidates.is_empty() {
        return None;
    }

    let probes = candidates.into_iter().map(|sock_path| {
        let target = target.to_string();
        async move {
            tokio::time::timeout(
                std::time::Duration::from_millis(300),
                probe_daemon_devices(sock_path.clone(), &target),
            )
            .await
            .ok()
            .flatten()
        }
    });

    // First daemon whose device path matches wins.
    join_all(probes).await.into_iter().flatten().next()
}

/// Open one UDS socket, send `hello` + `list_devices`, return a hit if
/// any device's path matches `target`.
pub async fn probe_daemon_devices(
    sock_path: std::path::PathBuf,
    target: &str,
) -> Option<ExistingDaemon> {
    let stream = UnixStream::connect(&sock_path).await.ok()?;
    let mut framed = Framed::new(stream, NdjsonCodec::new());

    // hello (auth_token=None — UDS is OS-authenticated)
    let hello = Request::new(
        RpcId::Number(1),
        "hello",
        serde_json::to_value(HelloParams {
            protocol_version: tether_protocol::PROTOCOL_VERSION.to_string(),
            client: tether_protocol::ClientInfo {
                name: "tether-probe".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                kind: "agent".into(),
            },
            auth_token: None,
        })
        .ok()?,
    );
    framed.send(Message::Request(hello)).await.ok()?;
    // Drain hello response (we don't care about its content).
    let _ = framed.next().await;

    // list_devices
    let list = Request::new(RpcId::Number(2), "list_devices", json!({}));
    framed.send(Message::Request(list)).await.ok()?;
    let resp = match framed.next().await? {
        Ok(Message::Response(r)) => r,
        _ => return None,
    };
    let result = match resp.payload {
        ResponsePayload::Ok { result } => result,
        _ => return None,
    };
    let devices = result.get("devices")?.as_array()?;
    for d in devices {
        let path = d.get("path").and_then(|s| s.as_str()).unwrap_or("");
        if path == target {
            let id = d.get("id").and_then(|s| s.as_str()).unwrap_or("").to_string();
            if id.is_empty() {
                return None; // shouldn't happen in v0.8+, but defensive
            }
            return Some(ExistingDaemon {
                socket: sock_path.to_string_lossy().to_string(),
                device_id: id,
            });
        }
    }
    None
}

/// RAII guard that owns the spawned daemon child. On drop, sends SIGTERM
/// (best-effort) and removes the temporary socket file.
pub struct DaemonGuard {
    pub child: Option<std::process::Child>,
    pub socket_path: std::path::PathBuf,
    pub log_path: Option<std::path::PathBuf>,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SIGTERM first; if the daemon ignores it we'd ideally escalate,
            // but for a one-shot client exit "best effort" is fine.
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        if let Some(p) = &self.log_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Find the `tetherd` binary, preferring the one next to the running
/// `tether` so that (`/usr/local/bin/tether`, `/usr/local/bin/tetherd`)
/// stays in sync.
pub fn find_tetherd() -> Result<std::path::PathBuf, CliError> {
    // 1. Same dir as our own binary.
    if let Ok(self_exe) = std::env::current_exe() {
        if let Some(dir) = self_exe.parent() {
            let candidate = dir.join("tetherd");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    // 2. Fall back to PATH.
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(':') {
            let candidate = std::path::Path::new(dir).join("tetherd");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(CliError::Connection(
        "tether: -D needs the `tetherd` binary; install it with the same package as tether"
            .into(),
    ))
}

pub async fn spawn_embedded_daemon(
    device: &str,
    baud: u32,
    cli: &mut Cli,
) -> Result<DaemonGuard, CliError> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let tetherd = find_tetherd()?;
    let pid = std::process::id();
    let nonce: u32 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let sock_path = std::path::PathBuf::from(format!("/tmp/tether-{pid}-{nonce}.sock"));
    let log_path = std::path::PathBuf::from(format!("/tmp/tether-{pid}-{nonce}.log"));

    let log_file = std::fs::File::create(&log_path).map_err(|e| {
        CliError::Connection(format!("tether: cannot create daemon log {log_path:?}: {e}"))
    })?;
    let log_for_err = log_file.try_clone().map_err(|e| {
        CliError::Connection(format!("tether: dup log fd: {e}"))
    })?;

    // If the operator requested `--tcp`, also expose the embedded daemon
    // over the network so a remote client (e.g. an AI agent in a VM) can
    // attach for the lifetime of this standalone session. We materialise
    // the auth token here so both the spawned daemon and this very client
    // process can find each other, and so we can print it to stderr before
    // dropping into the shell.
    let mut cmd = Command::new(&tetherd);
    cmd.arg("-D").arg(device)
        .arg("-b").arg(baud.to_string())
        .arg("-s").arg(&sock_path);

    let mut tcp_banner: Option<(String, String)> = None; // (bind, token)
    if let Some(tcp_bind) = cli.tcp.clone() {
        let token = cli
            .auth_token
            .clone()
            .unwrap_or_else(random_token_hex);
        cmd.arg("--tcp").arg(&tcp_bind)
            .arg("--auth-token").arg(&token);
        cli.auth_token = Some(token.clone());
        tcp_banner = Some((tcp_bind, token));
    }

    let child = cmd
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_for_err))
        .spawn()
        .map_err(|e| {
            let _ = std::fs::remove_file(&log_path);
            CliError::Connection(format!(
                "tether: failed to spawn {tetherd:?}: {e}"
            ))
        })?;

    let mut guard = DaemonGuard {
        child: Some(child),
        socket_path: sock_path.clone(),
        log_path: Some(log_path.clone()),
    };

    // Wait up to 5s for the daemon to bind its socket. If the child dies
    // before then, surface the captured banner/log so the user can see why.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if sock_path.exists() {
            // Override the socket the rest of the client logic will dial.
            cli.socket = Some(sock_path.to_string_lossy().into_owned());
            // Surface the TCP listener info to the user *before* the shell
            // takes over the terminal. Remote attachers need the token and
            // an endpoint they can reach.
            if let Some((bind, token)) = &tcp_banner {
                eprintln!();
                eprintln!("tether: also listening on tcp://{bind}");
                eprintln!("tether:   auth token: {token}");
                eprintln!("tether:   remote clients:");
                eprintln!("tether:     TETHER_AUTH_TOKEN={token} \\");
                eprintln!("tether:       tether -s tcp://<this-host>:{} status", port_of(bind));
                eprintln!("tether:   (this daemon shuts down when you quit — Ctrl-A Q)");
                eprintln!();
            }
            return Ok(guard);
        }
        // Did the child exit early?
        if let Some(child) = guard.child.as_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                guard.child = None; // already reaped
                return Err(CliError::Connection(format!(
                    "tether: embedded tetherd exited (status {status}) before binding socket\
                     {}\n\n{log}",
                    dash_d_hint(device)
                )));
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(CliError::Connection(format!(
        "tether: embedded tetherd did not bind {sock_path:?} within 5s"
    )))
}

/// When `-D <VALUE>` fails to launch an embedded daemon and `VALUE` doesn't
/// look like a device path (no `/`, and nothing by that name on disk), the
/// most likely mistake is uppercase `-D` (standalone PATH) where lowercase
/// `-d` (select a device-id on an existing daemon) was meant. Return a hint
/// to splice into the error, or an empty string when `VALUE` really is a path.
pub fn dash_d_hint(value: &str) -> String {
    let looks_like_path = value.contains('/') || std::path::Path::new(value).exists();
    if looks_like_path {
        String::new()
    } else {
        format!(
            "\n\nhint: `-D {value}` starts a *new* standalone daemon and opens `{value}` as a \
             device path — which doesn't exist. To select a device named `{value}` on an \
             already-running daemon, use lowercase `-d {value}` instead."
        )
    }
}

/// 32-hex random token, matches the format `tetherd` itself uses when it
/// auto-generates a token. Pulled into a helper so the spawned daemon and
/// this client agree without round-tripping through the banner log.
pub fn random_token_hex() -> String {
    use uuid::Uuid;
    Uuid::new_v4().simple().to_string()
}

/// Extract the `PORT` from `HOST:PORT`; falls back to the whole string if
/// no `:` (shouldn't happen with our default-missing-value, but defensive).
pub fn port_of(bind: &str) -> &str {
    bind.rsplit_once(':').map(|(_, p)| p).unwrap_or(bind)
}

/// Build a friendly multi-line error when the local Unix socket can't be
/// dialed — the most common cause is "the daemon hasn't been started yet".
pub fn make_uds_connect_error(path: &str, e: std::io::Error) -> CliError {
    use std::io::ErrorKind;
    let cause = match e.kind() {
        ErrorKind::NotFound => "socket file does not exist (daemon not running?)",
        ErrorKind::ConnectionRefused => "connection refused (stale socket from a crashed daemon?)",
        _ => return CliError::Connection(format!("connect {path}: {e}")),
    };
    let msg = format!(
        "tether: cannot connect to {path} — {cause}\n\
         \n\
         For one-off use, just give the device path — no daemon needed:\n\
         \n\
         \x20\x20tether /dev/tty.usbserial-XXXX\n\
         \n\
         For long-lived multi-client use, start a daemon first:\n\
         \n\
         \x20\x20tetherd -D /dev/tty.usbserial-XXXX -b 115200\n\
         \n\
         Or expose it for remote agents:\n\
         \n\
         \x20\x20tetherd -D /dev/tty.usbserial-XXXX -b 115200 --tcp\n\
         \n\
         (Run `tetherd --help` for all options.)"
    );
    CliError::Connection(msg)
}

pub fn make_tcp_connect_error(addr: &str, e: std::io::Error) -> CliError {
    let msg = format!(
        "tether: cannot connect to tcp://{addr} — {e}\n\
         \n\
         Check that the daemon is running on the remote host with:\n\
         \n\
         \x20\x20tetherd -D /dev/tty.usbserial-XXXX -b 115200 --tcp\n\
         \n\
         If a firewall is in the way, ensure the port is open.\n\
         For TCP, set TETHER_AUTH_TOKEN or pass --auth-token."
    );
    CliError::Connection(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_port_choices_keeps_usb_cu_drops_tty_and_nonusb() {
        // Mirrors what macOS `available_ports()` returns: cu/tty pairs plus
        // virtual non-USB entries. Only the USB call-out (`cu.*`) nodes survive.
        let input = vec![
            ("/dev/cu.debug-console".to_string(), None),
            ("/dev/tty.debug-console".to_string(), None),
            (
                "/dev/cu.usbserial-0001".to_string(),
                Some("CP2102 USB to UART".to_string()),
            ),
            (
                "/dev/tty.usbserial-0001".to_string(),
                Some("CP2102 USB to UART".to_string()),
            ),
            ("/dev/cu.usbserial-3".to_string(), Some(String::new())),
            ("/dev/tty.usbserial-3".to_string(), Some(String::new())),
        ];
        let got = select_port_choices(input);
        let paths: Vec<&str> = got.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["/dev/cu.usbserial-0001", "/dev/cu.usbserial-3"]);
        // Label carries the description when present, bare path otherwise.
        assert_eq!(got[0].label, "/dev/cu.usbserial-0001  (CP2102 USB to UART)");
        assert_eq!(got[1].label, "/dev/cu.usbserial-3");
    }

    #[test]
    fn select_port_choices_keeps_linux_ttyusb() {
        // Linux nodes are `/dev/ttyUSB0` (no dot) — must NOT be filtered.
        let input = vec![
            ("/dev/ttyUSB0".to_string(), Some("FT232".to_string())),
            ("/dev/ttyACM0".to_string(), Some(String::new())),
        ];
        let paths: Vec<String> = select_port_choices(input)
            .into_iter()
            .map(|c| c.path)
            .collect();
        assert_eq!(paths, ["/dev/ttyUSB0", "/dev/ttyACM0"]);
    }
}
