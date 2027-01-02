//! Finding, starting and dialling the daemon, and the interactive pickers.

use std::io::IsTerminal;

use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio_util::codec::Framed;

use tether_protocol::NdjsonCodec;

use crate::cli::{is_scripted, Cli, Cmd, LogFileArgs, AGENTS_GUIDE};
use crate::history;
use crate::output::print_history;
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
    // Session-wide defaults, so that `-s` / `-d` needn't go on every command.
    // `-D` names a port of its own, which neither of them applies to.
    if cli.device.is_none() {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if cli.socket.is_none() && cli.name.is_none() {
            cli.socket = var("TETHER_SOCKET");
        }
        if cli.device_id.is_none() {
            cli.device_id = var("TETHER_DEVICE");
        }
    }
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
    // May we stop and ask? Not in commands meant for scripts, even on a PTY.
    let may_ask = interactive && !cli.json && !cli.cmd.as_ref().is_some_and(is_scripted);

    // Nobody at the default address: use the daemon that is running elsewhere,
    // typically the private one behind someone's `tether /dev/ttyUSB0`. This is
    // what lets an agent join a terminal that is already open.
    if !explicit_endpoint && cli.device.is_none() {
        if let Some(d) = find_other_daemon(cli.socket.as_deref().unwrap(), cli.device_id.as_deref(), may_ask).await? {
            if std::io::stderr().is_terminal() {
                eprintln!("tether: joining the daemon at {} ({})", d.socket, d.summary());
            }
            cli.socket = Some(d.socket);
        }
    }

    // The log file outlives the daemon, and looking at it is no reason to open
    // a port.
    if let (Some(Cmd::Log { lines, max_output_bytes, file, .. }), None) = (&cli.cmd, &cli.device) {
        if let (true, Endpoint::Uds(path)) = (file.wanted(), endpoint_kind(cli.socket.as_deref().unwrap())) {
            if !uds_daemon_alive(path).await {
                return read_log_files(&cli, file, *lines, *max_output_bytes);
            }
        }
    }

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
                            may_ask,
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
        if let Some((socket, device_id)) = find_daemon_managing_device(device).await {
            eprintln!(
                "tether: device {device} is already managed by daemon at {socket} (id: {device_id})"
            );
            eprintln!(
                "tether: attaching as a client — no new daemon spawned, the existing session keeps running."
            );
            cli.socket = Some(socket);
            if cli.device_id.is_none() {
                cli.device_id = Some(device_id);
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

/// `log --since ...` with no daemon running.
fn read_log_files(
    cli: &Cli,
    file: &LogFileArgs,
    lines: Option<usize>,
    max_output_bytes: u64,
) -> Result<(), CliError> {
    let mut q = file.query()?;
    q.lines = file.line_limit(lines);
    q.max_bytes = max_output_bytes as usize;
    let base = history::default_dir().unwrap_or_default();
    let none = |what: String| {
        CliError::Connection(format!("no daemon is running, and {what} in {}", base.display()))
    };
    let dir = match &cli.device_id {
        Some(id) => history::device_dir(&base, id),
        None => {
            let mut dirs: Vec<_> = std::fs::read_dir(&base)
                .map(|d| d.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.is_dir()).collect())
                .unwrap_or_default();
            dirs.sort();
            match dirs.as_slice() {
                [] => return Err(none("there are no log files".into())),
                [one] => one.clone(),
                many => {
                    let names: Vec<_> =
                        many.iter().filter_map(|d| Some(d.file_name()?.to_string_lossy())).collect();
                    return Err(CliError::Usage(format!(
                        "no daemon is running, and there are logs of several devices; pick one with \
                         -d: {}",
                        names.join(", ")
                    )));
                }
            }
        }
    };
    let (text, truncated) = history::read(&dir, &q).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            none(format!("there is no log of {:?}", cli.device_id.as_deref().unwrap_or("?")))
        }
        _ => CliError::Connection(format!("reading {}: {e}", dir.display())),
    })?;
    if !cli.json {
        eprintln!("tether: no daemon is running; this is from {}", dir.display());
    }
    print_history(&text, truncated, q.lines, &dir.display().to_string(), cli.json);
    Ok(())
}

/// A daemon found running on this machine.
#[derive(Debug)]
pub struct LiveDaemon {
    pub socket: String,
    /// `(id, path)` of each device.
    pub devices: Vec<(String, String)>,
    /// Started by the current user.
    pub mine: bool,
}

impl LiveDaemon {
    fn summary(&self) -> String {
        let devices: Vec<String> =
            self.devices.iter().map(|(id, path)| format!("{id} = {path}")).collect();
        devices.join(", ")
    }
}

/// Every daemon with a Unix socket in the usual places: `/tmp/tetherd*.sock`,
/// and `/tmp/tether-*.sock` for the private ones of standalone mode. Sockets
/// that don't answer within 300 ms (left over from a crash) are skipped. TCP
/// daemons always need an explicit `-s`.
async fn live_daemons() -> Vec<LiveDaemon> {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid has no preconditions and can't fail.
    let me = unsafe { libc::geteuid() };
    let Ok(entries) = std::fs::read_dir("/tmp") else { return Vec::new() };
    let probes = entries.filter_map(|e| e.ok()).filter_map(|e| {
        let name = e.file_name().into_string().ok()?;
        let ours = name.starts_with("tetherd") || name.starts_with("tether-");
        if !ours || !name.ends_with(".sock") {
            return None;
        }
        let mine = e.metadata().ok()?.uid() == me;
        let socket = format!("/tmp/{name}");
        Some(async move {
            let limit = std::time::Duration::from_millis(300);
            let devices = tokio::time::timeout(limit, probe_daemon(&socket)).await.ok()??;
            Some(LiveDaemon { socket, devices, mine })
        })
    });
    let mut found: Vec<LiveDaemon> =
        futures::future::join_all(probes).await.into_iter().flatten().collect();
    found.sort_by(|a, b| a.socket.cmp(&b.socket));
    found
}

/// The daemon to use when nothing listens on `default`. `None` if something
/// does, or if there is no other daemon either.
async fn find_other_daemon(
    default: &str,
    device_id: Option<&str>,
    may_ask: bool,
) -> Result<Option<LiveDaemon>, CliError> {
    if uds_daemon_alive(default).await {
        return Ok(None);
    }
    // Only our own: joining happens without being asked for by name.
    let mut found = live_daemons().await;
    found.retain(|d| d.mine);
    if let Some(id) = device_id {
        if found.iter().any(|d| d.devices.iter().any(|(x, _)| x == id)) {
            found.retain(|d| d.devices.iter().any(|(x, _)| x == id));
        }
    }
    if found.len() <= 1 {
        return Ok(found.pop());
    }
    let labels: Vec<String> =
        found.iter().map(|d| format!("{}  ({})", d.socket, d.summary())).collect();
    match pick_index("tether: several daemons are running. Pick one:", &labels, may_ask) {
        Some(i) => Ok(Some(found.swap_remove(i))),
        None => Err(CliError::Connection(format!(
            "several daemons are running; pick one with -s <socket>:\n  {}",
            labels.join("\n  ")
        ))),
    }
}

/// The daemon that already manages the port in a `-D` value, if any, and the
/// device's id there. Starting a second one would have both read from the port
/// and garble the session that is already open.
async fn find_daemon_managing_device(spec: &str) -> Option<(String, String)> {
    let target = port_identity(spec_path(spec));
    live_daemons().await.into_iter().find_map(|d| {
        let (id, _) = d.devices.into_iter().find(|(_, path)| port_identity(path) == target)?;
        Some((d.socket, id))
    })
}

/// The path in `[ID=]PATH[,KEY=VAL...]`.
fn spec_path(spec: &str) -> &str {
    let head = spec.split(',').next().unwrap_or(spec);
    head.split_once('=').map_or(head, |(_, path)| path)
}

/// Make two names of one port compare equal: symlinks (`/dev/serial/by-id/...`)
/// and the macOS `tty.` / `cu.` pairs.
fn port_identity(path: &str) -> String {
    let real = std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    match real.strip_prefix("/dev/tty.") {
        Some(rest) => format!("/dev/cu.{rest}"),
        None => real,
    }
}

/// Ask one daemon for its devices, as `(id, path)`.
async fn probe_daemon(socket: &str) -> Option<Vec<(String, String)>> {
    let stream = UnixStream::connect(socket).await.ok()?;
    let mut framed = Framed::new(stream, NdjsonCodec::new());
    let mut next_id = 1;
    let hello = json!({
        "protocol_version": tether_protocol::PROTOCOL_VERSION,
        "client": {"name": "tether-probe", "version": env!("CARGO_PKG_VERSION"), "kind": "agent"},
    });
    call(&mut framed, &mut next_id, "hello", hello).await.ok()?;
    let v = call(&mut framed, &mut next_id, "list_devices", json!({})).await.ok()?;
    let text = |v: &serde_json::Value| v.as_str().map(String::from);
    v["devices"].as_array()?.iter().map(|d| Some((text(&d["id"])?, text(&d["path"])?))).collect()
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
            // SIGTERM first, so that it finishes its log file.
            // SAFETY: the child isn't reaped yet, so the pid is still its own.
            unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
            for _ in 0..50 {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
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

    #[test]
    fn spec_path_ignores_id_and_settings() {
        assert_eq!(spec_path("/dev/ttyUSB0"), "/dev/ttyUSB0");
        assert_eq!(spec_path("b0=/dev/ttyUSB0"), "/dev/ttyUSB0");
        assert_eq!(spec_path("/dev/ttyUSB0,shell=uboot,prompt==> "), "/dev/ttyUSB0");
    }

    #[test]
    fn port_identity_joins_macos_pairs() {
        assert_eq!(port_identity("/dev/tty.usb-nope"), port_identity("/dev/cu.usb-nope"));
        assert_ne!(port_identity("/dev/ttyUSB98"), port_identity("/dev/ttyUSB99"));
    }
}
