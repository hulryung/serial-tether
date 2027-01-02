//! `tether start` / `tether stop`: the daemon that stays in the background, and
//! the config file it reads its boards from.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio_util::codec::Framed;
use toml_edit::{DocumentMut, Item, Table};

use tether_protocol::NdjsonCodec;

use crate::config::{self, Config, DeviceEntry};
use crate::connect::{
    discover_usb_ports, endpoint_kind, find_daemon_managing_device, find_tetherd, Endpoint,
};
use crate::ports::{self, UsbPort};
use crate::rpc::{call, CliError};

/// Comes before the boards in a new config file.
const NEW_FILE: &str = "\
# The boards `tether start` keeps open. Edit freely, then `tether stop` and
# `tether start`. Each takes the keys of a `tetherd -D` spec: baud, parity, shell,
# prompt, pty, ... `usb` finds the board when its port gets another name.
# https://github.com/hulryung/serial-tether/blob/main/docs/CLI_REFERENCE.md#config-file

";

fn usage(m: impl Into<String>) -> CliError {
    CliError::Usage(m.into())
}

/// The Unix socket `-s` / `--name` / `TETHER_SOCKET` stand for.
fn local_socket<'a>(endpoint: &'a str, what: &str) -> Result<&'a str, CliError> {
    match endpoint_kind(endpoint) {
        Endpoint::Uds(path) => Ok(path),
        Endpoint::Tcp(_) => Err(usage(format!(
            "`tether {what}` only works for a daemon on this machine, not {endpoint}"
        ))),
    }
}

// ---------- start ----------

/// Save the boards in `specs`, and have a daemon running with all saved ones.
pub async fn start(
    endpoint: &str,
    specs: &[String],
    baud: Option<u32>,
    config: Option<PathBuf>,
    json: bool,
) -> Result<(), CliError> {
    let socket = local_socket(endpoint, "start")?;
    let path = config
        .or_else(config::default_path)
        .ok_or_else(|| usage("no home directory to keep the config file in; use --config FILE"))?;
    // Not relative to where the daemon happens to run.
    let path = std::path::absolute(&path)?;
    let running = UnixStream::connect(socket).await.is_ok();

    if !running || !specs.is_empty() {
        let mut doc = read_doc(&path)?;
        let changed = update_doc(&mut doc, specs, baud)?;
        if running && changed {
            return Err(usage(format!(
                "a daemon is already running at {socket}, with other settings. \
                 Nothing was changed; run `tether stop` first, then this again"
            )));
        }
        if !running {
            let c = Config::from_doc(&doc).map_err(|e| usage(format!("{}: {e}", path.display())))?;
            refuse_ports_in_use(&c).await?;
            let tetherd = find_tetherd()?;
            save_checked(&tetherd, &path, &doc, changed)?;
            spawn(&tetherd, &path, socket).await?;
        }
    }

    let (pid, devices) = settled_devices(socket).await?;
    if json {
        let v = json!({
            "started": !running, "socket": socket, "pid": pid,
            "config": path, "log": log_path(socket), "devices": devices,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return Ok(());
    }
    println!("{}", if running { "already running" } else { "running in the background" });
    for d in &devices {
        let text = |k: &str| d[k].as_str().unwrap_or("?");
        let state = match (d["connected"] == json!(true), d["connect_error"].as_str()) {
            (true, _) => "connected".to_string(),
            (_, Some(e)) => format!("waiting: {e}"),
            _ => "waiting".to_string(),
        };
        println!("  {}  {}  {} baud  {state}", text("id"), text("path"), d["baud"]);
    }
    if !running {
        println!("config: {}", path.display());
        println!("log:    {}", log_path(socket).display());
    }
    Ok(())
}

fn read_doc(path: &Path) -> Result<DocumentMut, CliError> {
    match fs::read_to_string(path) {
        Ok(text) => text.parse().map_err(|e| usage(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(e) => Err(usage(format!("cannot read {}: {e}", path.display()))),
    }
}

/// Add or update the devices in `specs`. Without any, and with none in the file
/// yet, take the only USB port there is. True if that changed anything.
fn update_doc(doc: &mut DocumentMut, specs: &[String], baud: Option<u32>) -> Result<bool, CliError> {
    let usb = ports::usb_ports();
    let found;
    let mut specs = specs;
    if specs.is_empty() {
        if doc.get("device").and_then(Item::as_table_like).is_some_and(|t| !t.is_empty()) {
            return match baud {
                Some(_) => Err(usage("--baud needs the port it is for: tether start board0=/dev/... -b ...")),
                None => Ok(false),
            };
        }
        found = [only_usb_port()?];
        specs = &found;
    }
    let before = doc.to_string();
    for spec in specs {
        set_device(doc, spec, baud, &usb)?;
    }
    Ok(doc.to_string() != before)
}

fn only_usb_port() -> Result<String, CliError> {
    let found = discover_usb_ports();
    match &found[..] {
        [one] => Ok(one.path.clone()),
        [] => Err(CliError::Connection(
            "no USB serial port found. Plug the board in, or name its port: \
             tether start board0=/dev/<port>"
                .into(),
        )),
        many => {
            let args: Vec<String> =
                many.iter().enumerate().map(|(i, p)| format!("board{i}={}", p.path)).collect();
            Err(usage(format!(
                "several serial ports found. Name the boards, for example:\n  tether start {}",
                args.join(" ")
            )))
        }
    }
}

/// Write one `[ID=]PATH[,KEY=VAL...]` into the file. What the spec doesn't
/// mention stays as it was.
fn set_device(
    doc: &mut DocumentMut,
    spec: &str,
    baud: Option<u32>,
    usb: &[UsbPort],
) -> Result<(), CliError> {
    let mut parts = spec.split(',');
    let head = parts.next().unwrap_or_default();
    let (id, port) = match head.split_once('=') {
        Some((id, port)) => (Some(id), port),
        None => (None, head),
    };
    if port.is_empty() || id == Some("") {
        return Err(usage(format!("expected [NAME=]PORT, got {head:?}")));
    }
    let known = Config::from_doc(doc).map_err(usage)?.devices;
    let now = ports::usb_id_of(port, usb);
    let id = match id {
        Some(id) => id.to_string(),
        None => name_for(port, now.as_ref(), &known),
    };
    let old = known.iter().find(|d| d.id == id);
    if !Path::new(port).exists() && old.is_none_or(|d| d.port != port) {
        return Err(usage(format!("{port} does not exist. `ls /dev/cu.* /dev/ttyUSB* /dev/ttyACM*` \
                                  shows the ports; plug the board in to add it")));
    }

    let devices = doc.entry("device").or_insert_with(|| {
        let mut t = Table::new();
        t.set_implicit(true); // no bare `[device]` line
        Item::Table(t)
    });
    let t = devices
        .as_table_like_mut()
        .ok_or_else(|| usage("`device` must be a table: [device.NAME]"))?
        .entry(&id)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .expect("checked by Config::from_doc");
    let mut set = |key: &str, mut value: toml_edit::Value| {
        if let Some(old) = t.get(key).and_then(Item::as_value) {
            let plain = |v: &toml_edit::Value| (v.as_str().map(String::from), v.as_integer(), v.as_bool());
            if plain(old) == plain(&value) {
                return; // keep its quotes
            }
            *value.decor_mut() = old.decor().clone(); // and a comment behind it
        }
        t.insert(key, Item::Value(value));
    };
    set("port", port.into());
    // Unplugged right now: keep what is known about it.
    let forget_usb = now.is_none() && old.is_some_and(|d| d.port != port);
    if let Some(mut now) = now {
        // The interface only matters if the adapter has several ports.
        let several = usb
            .iter()
            .filter(|p| p.path.starts_with("/dev/tty.") == port.starts_with("/dev/tty."))
            .filter(|p| ports::UsbId { interface: None, ..now.clone() }.matches(&p.usb))
            .count()
            > 1;
        if !several {
            now.interface = None;
        }
        set("usb", now.to_string().into());
    }
    let mut has_baud = old.is_some_and(|d| d.option("baud").is_some());
    if let Some(b) = baud {
        set("baud", i64::from(b).into());
        has_baud = true;
    }
    for kv in parts {
        let (k, v) = match kv.split_once('=') {
            Some((k, v)) => (k.trim(), v.parse::<i64>().map_or_else(|_| v.into(), Into::into)),
            None => (kv.trim(), true.into()),
        };
        has_baud |= k == "baud";
        set(k, v);
    }
    // Spell it out, as the setting people look for first.
    if !has_baud && old.is_none() && doc.get("baud").is_none() {
        doc["device"][&id]["baud"] = toml_edit::value(115200);
    }
    if forget_usb && !spec.contains(",usb=") {
        if let Some(t) = doc["device"][&id].as_table_like_mut() {
            t.remove("usb");
        }
    }
    Ok(())
}

/// The name of the board at `port`: the one it has in the file, or the next free
/// `boardN`. Not the port's name, since that can change.
fn name_for(port: &str, usb: Option<&ports::UsbId>, known: &[DeviceEntry]) -> String {
    let same = |d: &&DeviceEntry| {
        d.port == port
            || usb.is_some_and(|u| {
                // Without a serial number it could be another one just like it.
                u.serial.is_some()
                    && d.option("usb").and_then(|s| s.parse().ok()).is_some_and(|k| u.matches(&k))
            })
    };
    if let Some(d) = known.iter().find(same) {
        return d.id.clone();
    }
    (0..).map(|n| format!("board{n}")).find(|n| known.iter().all(|d| d.id != *n)).unwrap()
}

/// Two daemons on one port garble each other's sessions.
async fn refuse_ports_in_use(c: &Config) -> Result<(), CliError> {
    let usb = ports::usb_ports();
    for d in &c.devices {
        let id = d.option("usb").and_then(|s| s.parse().ok());
        let target = ports::Target { path: d.port.clone(), pinned: id.is_some(), usb: id };
        let Ok(path) = ports::locate(&target, &usb, &[]) else { continue };
        if let Some((socket, _)) = find_daemon_managing_device(&path).await {
            return Err(CliError::Connection(format!(
                "{path} is already open in another tether daemon ({socket}), probably a \
                 `tether {path}` terminal. Close that first"
            )));
        }
    }
    Ok(())
}

/// Have the daemon check the config, then put it in place. A file with a mistake
/// in it never replaces one that works.
fn save_checked(
    tetherd: &Path,
    path: &Path,
    doc: &DocumentMut,
    changed: bool,
) -> Result<(), CliError> {
    // Through a link, as dotfile managers make, rather than replacing it.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let io = |e: std::io::Error| usage(format!("cannot write {}: {e}", target.display()));
    let candidate = if changed {
        let dir = target.parent().unwrap_or(Path::new("/"));
        fs::create_dir_all(dir).map_err(io)?;
        let tmp = dir.join(format!(".config.toml.{}", std::process::id()));
        // It may hold the auth token.
        let mode = fs::metadata(&target).map_or(0o600, |m| m.permissions().mode() & 0o777);
        let mut f = fs::OpenOptions::new()
            .write(true).create(true).truncate(true).mode(mode).open(&tmp).map_err(io)?;
        let header = if target.exists() { "" } else { NEW_FILE };
        f.write_all(format!("{header}{doc}").as_bytes()).and_then(|()| f.sync_all()).map_err(io)?;
        tmp
    } else {
        target.clone()
    };
    let checked = Command::new(tetherd).arg("--check-config").arg("--config").arg(&candidate).output();
    let ok = matches!(&checked, Ok(o) if o.status.success());
    if ok && changed {
        fs::rename(&candidate, &target).map_err(io)?;
    } else if changed {
        let _ = fs::remove_file(&candidate);
    }
    match checked {
        Ok(_) if ok => Ok(()),
        Ok(o) => {
            let why = String::from_utf8_lossy(&o.stderr).trim().replace(
                &candidate.display().to_string(),
                &target.display().to_string(),
            );
            Err(usage(why.strip_prefix("Error: ").unwrap_or(&why)))
        }
        Err(e) => Err(CliError::Connection(format!("cannot run {}: {e}", tetherd.display()))),
    }
}

/// Where the background daemon writes its own messages.
fn log_path(socket: &str) -> PathBuf {
    let name = Path::new(socket).file_stem().unwrap_or("tetherd".as_ref()).to_string_lossy();
    config::xdg_dir("XDG_STATE_HOME", ".local/state")
        .map(|d| d.join("tether"))
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("{name}.log"))
}

/// Start `tetherd` so that it outlives this process, its terminal and the login
/// session, and wait until it accepts connections.
async fn spawn(tetherd: &Path, config: &Path, socket: &str) -> Result<(), CliError> {
    let log = log_path(socket);
    let open_log = || -> std::io::Result<fs::File> {
        fs::create_dir_all(log.parent().expect("has a file name"))?;
        // Keep the previous one: it says why the last daemon ended.
        let _ = fs::rename(&log, log.with_extension("log.old"));
        // The banner shows the auth token.
        fs::OpenOptions::new().append(true).create(true).mode(0o600).open(&log)
    };
    let fail = |e: std::io::Error| CliError::Connection(format!("cannot start the daemon: {e}"));
    let out = open_log().map_err(|e| {
        CliError::Connection(format!("cannot write the daemon's log {}: {e}", log.display()))
    })?;
    let mut cmd = Command::new(tetherd);
    cmd.arg("--config").arg(config)
        .arg("-s").arg(std::path::absolute(socket)?)
        .current_dir("/")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(fail)?)
        .stderr(out);
    // SAFETY: setsid is async-signal-safe and touches no memory.
    unsafe {
        cmd.pre_exec(|| {
            // Away from this terminal, so that closing it sends no SIGHUP.
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(fail)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if UnixStream::connect(socket).await.is_ok() {
            return Ok(());
        }
        let ended = child.try_wait().ok().flatten();
        if ended.is_some() || Instant::now() > deadline {
            let _ = child.kill();
            let said = fs::read_to_string(&log).unwrap_or_default();
            return Err(CliError::Connection(format!(
                "the daemon did not start ({}):\n{}",
                ended.map_or("no answer within 5 s".into(), |s| s.to_string()),
                said.trim()
            )));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// The daemon's process id and devices, once each has either connected or said
/// why it can't.
async fn settled_devices(socket: &str) -> Result<(Option<i32>, Vec<Value>), CliError> {
    let stream = UnixStream::connect(socket).await?;
    let pid = stream.peer_cred().ok().and_then(|c| c.pid());
    let mut framed = Framed::new(stream, NdjsonCodec::new());
    let mut next_id = 1;
    let hello = json!({
        "protocol_version": tether_protocol::PROTOCOL_VERSION,
        "client": {"name": "tether-start", "version": env!("CARGO_PKG_VERSION"), "kind": "human"},
    });
    call(&mut framed, &mut next_id, "hello", hello).await?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let v = call(&mut framed, &mut next_id, "list_devices", json!({})).await?;
        let devices = v["devices"].as_array().cloned().unwrap_or_default();
        let settled = |d: &Value| d["connected"] == json!(true) || d["connect_error"].is_string();
        if devices.iter().all(settled) || Instant::now() > deadline {
            return Ok((pid, devices));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

// ---------- stop ----------

pub async fn stop(endpoint: &str, json: bool) -> Result<(), CliError> {
    let socket = local_socket(endpoint, "stop")?;
    let report = |stopped: bool, pid: Option<i32>| {
        if json {
            let v = json!({"stopped": stopped, "socket": socket, "pid": pid});
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        } else if stopped {
            println!("stopped");
        } else {
            println!("not running (nothing listens on {socket})");
        }
    };
    let Ok(mut stream) = UnixStream::connect(socket).await else {
        report(false, None);
        return Ok(());
    };
    let pid = stream.peer_cred().ok().and_then(|c| c.pid()).filter(|p| *p > 1).ok_or_else(|| {
        CliError::Connection(format!("cannot tell which process listens on {socket}"))
    })?;
    // SAFETY: plain FFI call. `pid` has just accepted our connection.
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(CliError::Connection(format!("cannot stop the daemon (process {pid}): {e}")));
    }
    // It hangs up when it ends; wait for the process too, so that the ports are
    // free for whatever runs next.
    let gone = async {
        let mut buf = [0u8; 256];
        while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
        while alive(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(10), gone).await.is_err() {
        return Err(CliError::Connection(format!(
            "told the daemon (process {pid}) to stop, but it is still running after 10 s"
        )));
    }
    report(true, Some(pid));
    Ok(())
}

fn alive(pid: i32) -> bool {
    // A zombie holds no ports; its parent may never collect it (containers).
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        return !stat.rsplit(')').next().is_some_and(|s| s.trim_start().starts_with('Z'));
    }
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb(list: &[(&str, &str)]) -> Vec<UsbPort> {
        list.iter()
            .map(|(path, id)| UsbPort { path: path.to_string(), usb: id.parse().unwrap() })
            .collect()
    }

    // /dev/null and friends stand in for ports that exist.
    #[test]
    fn records_port_usb_and_baud() {
        let mut doc = DocumentMut::new();
        let ports = usb(&[("/dev/null", "10c4:ea60:A#0"), ("/dev/zero", "10c4:ea60:B#0")]);
        set_device(&mut doc, "/dev/null", None, &ports).unwrap();
        set_device(&mut doc, "lab=/dev/zero,shell=uboot,pty", Some(9600), &ports).unwrap();
        assert_eq!(
            doc.to_string(),
            "[device.board0]\nport = \"/dev/null\"\nusb = \"10c4:ea60:A\"\nbaud = 115200\n\
             \n[device.lab]\nport = \"/dev/zero\"\nusb = \"10c4:ea60:B\"\nbaud = 9600\n\
             shell = \"uboot\"\npty = true\n"
        );
    }

    #[test]
    fn keeps_what_a_person_wrote() {
        let text = "# mine\n[device.a]\nport = '/dev/null' # left\nbaud = 9600\nprompt = 'x> '\n";
        let mut doc: DocumentMut = text.parse().unwrap();
        // Same port, by path alone: same board, nothing to do.
        set_device(&mut doc, "/dev/null", None, &[]).unwrap();
        assert_eq!(doc.to_string(), text);
        set_device(&mut doc, "a=/dev/null", Some(115200), &[]).unwrap();
        assert_eq!(doc.to_string(), text.replace("9600", "115200"));
    }

    #[test]
    fn knows_a_board_that_moved() {
        let mut doc: DocumentMut =
            "[device.a]\nport = '/dev/ttyUSB0'\nusb = '10c4:ea60:A'\n".parse().unwrap();
        set_device(&mut doc, "/dev/null", None, &usb(&[("/dev/null", "10c4:ea60:A")])).unwrap();
        let c = Config::from_doc(&doc).unwrap();
        assert_eq!((c.devices.len(), c.devices[0].port.as_str()), (1, "/dev/null"));
        // Another port without USB identity: the old one no longer applies.
        set_device(&mut doc, "a=/dev/zero", None, &[]).unwrap();
        assert_eq!(Config::from_doc(&doc).unwrap().devices[0].option("usb"), None);
    }

    #[test]
    fn refuses_a_port_that_is_not_there() {
        let mut doc = DocumentMut::new();
        assert!(set_device(&mut doc, "a=/dev/nope", None, &[]).is_err());
        assert!(doc.is_empty());
    }

    #[test]
    fn numbers_the_interface_only_for_multi_port_adapters() {
        let mut doc = DocumentMut::new();
        let ports = usb(&[("/dev/null", "0403:6010:F#0"), ("/dev/zero", "0403:6010:F#1")]);
        set_device(&mut doc, "b=/dev/zero", None, &ports).unwrap();
        assert!(doc.to_string().contains("usb = \"0403:6010:F#1\""), "{doc}");
    }
}
