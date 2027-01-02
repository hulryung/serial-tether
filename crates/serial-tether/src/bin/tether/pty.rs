//! `tether pty`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::io::{unix::AsyncFd, AsyncRead, AsyncWrite, Interest};
use tokio_util::codec::Framed;

use tether_protocol::message::{ResponsePayload, RpcId};
use tether_protocol::{LockParams, Message, NdjsonCodec, Notification, Request, Response, SendParams};

use crate::rpc::{attach, call, is_method_not_found, CliError};

// ──────────────────────────────────────────────────────────────────────────
// `tether pty` — on-demand, client-side virtual serial port.
//
// Mirrors tetherd's daemon-side `pty=` bridge (see `tetherd/pty.rs`) but
// lives entirely in the client: `openpty()` runs here, so it works against a
// remote daemon too (`-s tcp://...`). Bytes flow over the *existing*
// protocol — `data` notifications in, pipelined `send` requests out — no
// daemon changes needed for the data path. Unix-only (openpty / termios /
// unix signals); every item below is `#[cfg(unix)]`.
// ──────────────────────────────────────────────────────────────────────────

/// Async wrapper around the pty master fd. Mirrors `tetherd`'s `PtyMaster`
/// (see `tetherd/pty.rs`); duplicated here because `tether` and `tetherd`
/// are separate binaries in this crate with no shared lib target.
pub struct PtyMaster {
    pub fd: AsyncFd<OwnedFd>,
}

impl PtyMaster {
    async fn read(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let mut guard = self.fd.readable().await?;
            let raw = self.fd.get_ref().as_raw_fd();
            // SAFETY: raw fd is valid; buf is a writable slice.
            let n = unsafe { libc::read(raw, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::WouldBlock {
                guard.clear_ready();
                continue;
            }
            return Err(e);
        }
    }

    async fn write_all(&self, mut data: &[u8]) -> std::io::Result<()> {
        while !data.is_empty() {
            let mut guard = self.fd.writable().await?;
            let raw = self.fd.get_ref().as_raw_fd();
            // SAFETY: raw fd is valid; data is a readable slice.
            let n = unsafe { libc::write(raw, data.as_ptr() as *const _, data.len()) };
            if n >= 0 {
                data = &data[n as usize..];
                continue;
            }
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::WouldBlock {
                guard.clear_ready();
                continue;
            }
            return Err(e);
        }
        Ok(())
    }
}

/// `openpty()` + raw termios + non-blocking master, matching `tetherd`'s
/// `create_pty` (see `tetherd/pty.rs`). Returns the async master, the
/// slave's `/dev/...` path, and the slave fd — the caller keeps the fd open
/// for as long as the virtual port should survive tool open/close cycles.
pub fn create_client_pty() -> Result<(PtyMaster, String, OwnedFd), CliError> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    unsafe { libc::cfmakeraw(&mut tio) };
    // SAFETY: out-params are valid; termios is initialized; win size null.
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            &mut tio,
            std::ptr::null_mut(),
        )
    };
    if r != 0 {
        return Err(CliError::Connection(format!(
            "tether pty: openpty: {}",
            std::io::Error::last_os_error()
        )));
    }

    let mut name_buf = [0 as libc::c_char; 256];
    // SAFETY: slave is a valid tty fd; buffer is sized.
    let rc = unsafe { libc::ttyname_r(slave, name_buf.as_mut_ptr(), name_buf.len()) };
    if rc != 0 {
        // SAFETY: both fds were just opened by openpty above.
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        return Err(CliError::Connection(format!(
            "tether pty: ttyname_r: {}",
            std::io::Error::from_raw_os_error(rc)
        )));
    }
    // SAFETY: ttyname_r NUL-terminated the buffer on success.
    let slave_name = unsafe { std::ffi::CStr::from_ptr(name_buf.as_ptr()) }
        .to_string_lossy()
        .into_owned();

    // Non-blocking master so AsyncFd can drive it.
    // SAFETY: master is a valid fd.
    unsafe {
        let flags = libc::fcntl(master, libc::F_GETFL);
        libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    // SAFETY: master/slave were just produced by openpty and are owned here.
    let master_owned = unsafe { OwnedFd::from_raw_fd(master) };
    let slave_owned = unsafe { OwnedFd::from_raw_fd(slave) };
    let afd = AsyncFd::with_interest(master_owned, Interest::READABLE | Interest::WRITABLE)
        .map_err(|e| CliError::Connection(format!("tether pty: AsyncFd for pty master: {e}")))?;
    Ok((PtyMaster { fd: afd }, slave_name, slave_owned))
}

/// Default symlink path for the `n`th virtual port of a device (or the
/// literal `"port"` fallback when no `-d` is given). Slots start at 1.
pub fn default_pty_link(id_or_port: &str, n: u32) -> String {
    format!("/tmp/tether-{id_or_port}-{n}.pty")
}

/// `kill(pid, 0)` liveness probe: `true` unless the pid is confirmed gone
/// (`ESRCH`). `EPERM` (exists, owned by someone else) and any other
/// unexpected errno are treated as "alive" — never guess a link is free.
pub fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 probes existence; it delivers nothing.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Pure decision behind the `.pid` sidecar staleness check: given the
/// sidecar's raw contents (`None` if missing/unreadable) and a liveness
/// probe, decide whether the recorded holder is confirmed gone. `None`
/// means "can't tell" (missing/unreadable/non-numeric) — the caller must
/// treat that the same as "still alive".
pub fn pid_sidecar_is_stale(contents: Option<&str>, probe: impl Fn(i32) -> bool) -> Option<bool> {
    let pid: i32 = contents?.trim().parse().ok()?;
    Some(!probe(pid))
}

/// If `<link>.pid` names a process that's confirmed gone, remove the stale
/// link + sidecar and report `true` (caller should retry the claim).
/// Otherwise (alive, or we can't tell) leaves everything alone.
pub fn reclaim_if_stale(link: &str) -> bool {
    let sidecar = format!("{link}.pid");
    let contents = std::fs::read_to_string(&sidecar).ok();
    if pid_sidecar_is_stale(contents.as_deref(), process_alive) == Some(true) {
        let _ = std::fs::remove_file(link);
        let _ = std::fs::remove_file(&sidecar);
        true
    } else {
        false
    }
}

/// Atomically claim `link` -> `slave`. A live collision reports `Ok(false)`
/// ("busy, try something else"); a stale one is reclaimed and retried
/// transparently. Never removes a link without first proving its holder is
/// dead — a stale link can point at a pty slave the OS has since recycled
/// to an unrelated process.
pub fn try_claim_link(link: &str, slave: &str) -> Result<bool, CliError> {
    loop {
        match std::os::unix::fs::symlink(slave, link) {
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if reclaim_if_stale(link) {
                    continue; // same path, now clear — retry once
                }
                return Ok(false);
            }
            Err(e) => return Err(CliError::Connection(format!("tether pty: symlink {link}: {e}"))),
        }
    }
}

/// Claim a link for the virtual port: `--link PATH` verbatim, or the
/// default `/tmp/tether-<id-or-port>-<n>.pty` sequence starting at `n=1`.
/// On success, writes our pid into `<link>.pid` so a future invocation can
/// tell a stale leftover from one that's still running.
pub fn claim_link(explicit: Option<&str>, id_or_port: &str, slave: &str) -> Result<String, CliError> {
    let link = match explicit {
        Some(path) => {
            if !try_claim_link(path, slave)? {
                return Err(CliError::Connection(format!(
                    "tether pty: --link {path} is busy (claimed by a live process)"
                )));
            }
            path.to_string()
        }
        None => {
            let mut claimed = None;
            for n in 1..=9999u32 {
                let candidate = default_pty_link(id_or_port, n);
                if try_claim_link(&candidate, slave)? {
                    claimed = Some(candidate);
                    break;
                }
            }
            claimed.ok_or_else(|| {
                CliError::Connection(
                    "tether pty: no free /tmp/tether-*.pty slot found (9999 in use?)".into(),
                )
            })?
        }
    };
    if let Err(e) = std::fs::write(format!("{link}.pid"), std::process::id().to_string()) {
        let _ = std::fs::remove_file(&link);
        return Err(CliError::Connection(format!("tether pty: write {link}.pid: {e}")));
    }
    Ok(link)
}

/// Removes the claimed symlink + `.pid` sidecar on every exit path
/// (including panics), so a crashed or interrupted `tether pty` never
/// leaves a stale link for the next invocation to trip over.
pub struct PtyLinkGuard {
    pub link: String,
}

impl Drop for PtyLinkGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.link);
        let _ = std::fs::remove_file(format!("{}.pid", self.link));
    }
}

/// Session label: `pty:<user>@<host>:<link>`, falling back to `pty:<link>`
/// if the hostname lookup fails. Best-effort — shows up in the daemon's
/// session listings so `status`/`list-devices` output identifies which
/// virtual port a session belongs to.
pub fn pty_label(link: &str) -> String {
    let user = std::env::var("USER").unwrap_or_else(|_| "?".to_string());
    match hostname_best_effort() {
        Some(host) => format!("pty:{user}@{host}:{link}"),
        None => format!("pty:{link}"),
    }
}

/// Who runs this client, for the log: `TETHER_USER`, else `user@host`.
pub fn user_name() -> String {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    if let Some(name) = var("TETHER_USER") {
        return name;
    }
    let host = hostname_best_effort().unwrap_or_default();
    let host = host.split('.').next().unwrap_or_default();
    match var("USER").or_else(|| var("LOGNAME")) {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    }
}

pub fn hostname_best_effort() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is a valid, sized C buffer for gethostname to fill.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r != 0 {
        return None;
    }
    // SAFETY: gethostname NUL-terminates the buffer on success.
    let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr() as *const libc::c_char) };
    cstr.to_str().ok().map(String::from)
}


/// Substitute `{}` in `args` with `path`; if no arg contains `{}`, append
/// `path` as a final argument. Pure so it's unit-tested without spawning.
pub fn substitute_link_placeholder(args: &[String], path: &str) -> Vec<String> {
    let mut found = false;
    let mut out: Vec<String> = args
        .iter()
        .map(|a| {
            if a.contains("{}") {
                found = true;
                a.replace("{}", path)
            } else {
                a.clone()
            }
        })
        .collect();
    if !found {
        out.push(path.to_string());
    }
    out
}

/// ≤1-per-window stderr rate limiter for the bridge's drop/error warnings.
pub struct RateLimiter {
    pub window: Duration,
    pub last: Option<Instant>,
}

impl RateLimiter {
    fn new(window: Duration) -> Self {
        Self { window, last: None }
    }

    /// `true` at most once per `window`; only print / reset counters when
    /// this returns `true`.
    fn ready(&mut self) -> bool {
        let now = Instant::now();
        match self.last {
            Some(t) if now.duration_since(t) < self.window => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

/// Check the pty slave's termios; if the attached tool switched it out of
/// raw mode (`ICANON`/`ECHO`, or `ICRNL`/`ONLCR` munging), reassert
/// `cfmakeraw` and report `true`. Left uncorrected, a cooked/echo slave
/// reflects device bytes back out over the bridge (an echo storm) and
/// mangles binary data.
pub fn reassert_raw_if_needed(slave_fd: RawFd) -> bool {
    let mut tio: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: slave_fd is a valid, open tty fd for the whole bridge's life.
    if unsafe { libc::tcgetattr(slave_fd, &mut tio) } != 0 {
        return false; // transient failure; we'll check again next tick
    }
    let cooked = tio.c_lflag & (libc::ICANON | libc::ECHO) != 0
        || tio.c_iflag & libc::ICRNL != 0
        || tio.c_oflag & libc::ONLCR != 0;
    if !cooked {
        return false;
    }
    unsafe { libc::cfmakeraw(&mut tio) };
    // SAFETY: same fd; termios now holds the raw settings we just built.
    unsafe { libc::tcsetattr(slave_fd, libc::TCSANOW, &tio) == 0 }
}

/// Spawn the `-- CMD ARG...` child once the port is ready. `{}` anywhere in
/// `exec` (including the command itself) is replaced by the link path;
/// `TETHER_PTY` is also set so scripts can pick it up without relying on
/// argv. Stdio is inherited so interactive tools (minicom, screen) work
/// normally.
pub fn spawn_exec_child(exec: &[String], link: &str) -> Result<tokio::process::Child, CliError> {
    let substituted = substitute_link_placeholder(exec, link);
    let (prog, args) = substituted
        .split_first()
        .ok_or_else(|| CliError::Connection("tether pty: -- needs a command".into()))?;
    tokio::process::Command::new(prog)
        .args(args)
        .env("TETHER_PTY", link)
        .spawn()
        .map_err(|e| CliError::Connection(format!("tether pty: exec {prog}: {e}")))
}

/// Waits on `child` if present; never resolves when it's `None`, so it's
/// safe to poll unconditionally as one arm of `tokio::select!`.
pub async fn wait_child(
    child: Option<&mut tokio::process::Child>,
) -> std::io::Result<std::process::ExitStatus> {
    match child {
        Some(c) => c.wait().await,
        None => std::future::pending().await,
    }
}

/// Parsed `tether pty` options, bundled into one struct so `pty_session`'s
/// signature stays under clippy's argument-count lint.
pub struct PtyOptions {
    pub device_id: Option<String>,
    pub link_arg: Option<String>,
    pub read_only: bool,
    pub lock: bool,
    pub exec: Vec<String>,
    pub force_json: bool,
}

/// `tether pty` entry point: create the pty, claim its link, attach the
/// session (optionally taking the writer lock), announce readiness, spawn
/// `-- CMD` if given, then bridge bytes until Ctrl-C / SIGTERM / child exit /
/// transport loss. See the `Cmd::Pty` doc comment for the user-facing
/// contract this implements.
pub async fn pty_session<S>(
    mut framed: Framed<S, NdjsonCodec>,
    mut next_id: i64,
    opts: PtyOptions,
) -> Result<(), CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use std::io::Write as _;
    let PtyOptions { device_id, link_arg, read_only, lock, exec, force_json } = opts;

    // 1. Create the pty before touching the daemon at all — a failure here
    //    (no pty slots, sandboxed host, …) shouldn't leave a session
    //    attached with nothing to bridge to.
    let (master, slave_name, slave_keep) = create_client_pty()?;
    let slave_raw_fd = slave_keep.as_raw_fd();

    // 2. Claim the symlink.
    let id_or_port = device_id.as_deref().unwrap_or("port");
    let link = claim_link(link_arg.as_deref(), id_or_port, &slave_name)?;
    let _link_guard = PtyLinkGuard { link: link.clone() };

    // 3. Attach the session.
    let mode = if read_only { "ro" } else { "rw" };
    let label = pty_label(&link);
    let session_id =
        attach(&mut framed, &mut next_id, "now", device_id.as_deref(), mode, &label).await?;

    // 4. --lock.
    if lock {
        let p = LockParams {
            session_id: session_id.clone(),
            device_id: device_id.clone(),
            preempt: "queue".into(),
        };
        match call(&mut framed, &mut next_id, "lock", serde_json::to_value(p).unwrap()).await {
            Ok(v) => {
                if !v.get("locked").and_then(|b| b.as_bool()).unwrap_or(false) {
                    return Err(CliError::Connection(format!(
                        "tether pty: --lock: daemon did not confirm the lock ({v})"
                    )));
                }
                eprintln!("tether: writer lock held for this session");
            }
            Err(e) if is_method_not_found(&e) => {
                eprintln!("tether: this daemon doesn't support --lock (upgrade tetherd)");
                return Err(CliError::RemoteExit(2));
            }
            Err(e) => return Err(e),
        }
    }

    // 5. Readiness — exactly one stdout write, then flush.
    {
        let mut stdout = std::io::stdout().lock();
        if force_json {
            let line = json!({
                "event": "ready",
                "path": link,
                "device": device_id,
                "session_id": session_id,
            });
            let _ = writeln!(stdout, "{line}");
        } else if exec.is_empty() {
            let _ = writeln!(stdout, "{link}");
        }
        let _ = stdout.flush();
    }
    eprintln!("tether: virtual port ready: {link} (Ctrl-C to stop)");

    // 6. Optional `-- CMD`, spawned only after readiness is printed either
    //    way (CMD itself gets the path via `{}` / `TETHER_PTY`).
    let mut child = if exec.is_empty() {
        None
    } else {
        Some(spawn_exec_child(&exec, &link)?)
    };

    // 7. Bridge until Ctrl-C / SIGTERM / child exit / transport loss.
    run_pty_bridge(framed, session_id, master, slave_raw_fd, link, read_only, &mut child).await
}

/// The byte bridge itself, once setup (pty, link, attach, lock) is done.
pub async fn run_pty_bridge<S>(
    framed: Framed<S, NdjsonCodec>,
    session_id: String,
    master: PtyMaster,
    slave_raw_fd: RawFd,
    link: String,
    read_only: bool,
    child: &mut Option<tokio::process::Child>,
) -> Result<(), CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut sink, mut source) = framed.split();
    let mut next_id: i64 = 1;

    let mut write_drop_limiter = RateLimiter::new(Duration::from_secs(5));
    let mut read_only_limiter = RateLimiter::new(Duration::from_secs(5));
    let mut send_err_limiter = RateLimiter::new(Duration::from_secs(5));
    let mut dropped_write_bytes: u64 = 0;
    let mut dropped_typed_bytes: u64 = 0;

    let mut termios_tick = tokio::time::interval(Duration::from_millis(500));
    termios_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| CliError::Connection(format!("tether pty: sigterm handler: {e}")))?;

    let mut master_buf = [0u8; 4096];

    let outcome = loop {
        tokio::select! {
            biased;

            _ = tokio::signal::ctrl_c() => {
                eprintln!("tether: stopping ({link})");
                break Ok(());
            }
            _ = sigterm.recv() => {
                eprintln!("tether: stopping ({link})");
                break Ok(());
            }
            status = wait_child(child.as_mut()) => {
                let code = match status {
                    Ok(s) => s.code().map(|c| c as u8).unwrap_or(1), // signal death → 1
                    Err(e) => {
                        eprintln!("tether: waiting on child failed: {e}");
                        1
                    }
                };
                eprintln!("tether: child exited ({code}); stopping bridge");
                break Err(CliError::RemoteExit(code));
            }

            // tool → device: read the pty master, fire a pipelined `send`
            // (no waiting on its response — see the `source.next()` arm).
            r = master.read(&mut master_buf) => {
                match r {
                    Ok(0) => tokio::time::sleep(Duration::from_millis(50)).await,
                    Ok(n) => {
                        if read_only {
                            dropped_typed_bytes += n as u64;
                            if read_only_limiter.ready() {
                                eprintln!(
                                    "tether: read-only: dropped {dropped_typed_bytes} bytes typed into {link}"
                                );
                                dropped_typed_bytes = 0;
                            }
                        } else {
                            let id = next_id;
                            next_id += 1;
                            let p = SendParams {
                                session_id: session_id.clone(),
                                data: Some(base64::engine::general_purpose::STANDARD.encode(&master_buf[..n])),
                                data_text: None,
                                eat_echo: false,
                            };
                            let req = Request::new(RpcId::Number(id), "send", serde_json::to_value(p).unwrap());
                            if sink.send(Message::Request(req)).await.is_err() {
                                break Err(CliError::Connection("tether pty: daemon connection closed".into()));
                            }
                        }
                    }
                    Err(e) => break Err(CliError::Connection(format!("tether pty: pty master read: {e}"))),
                }
            }

            // device → tool (data notifications), plus responses to our
            // fire-and-forget `send`s (drained; only errors are surfaced).
            item = source.next() => {
                match item {
                    None => {
                        eprintln!("tether: daemon closed the connection — stopping ({link})");
                        // TODO: session resume within the daemon's 30s window.
                        break Err(CliError::Connection("daemon closed connection".into()));
                    }
                    Some(Err(e)) => break Err(CliError::Connection(format!("tether pty: codec error: {e}"))),
                    Some(Ok(Message::Response(Response { payload: ResponsePayload::Err { error }, .. }))) => {
                        if send_err_limiter.ready() {
                            eprintln!("tether: send error: {} ({})", error.message, error.code);
                        }
                    }
                    Some(Ok(Message::Response(_))) => {} // ok responses to fire-and-forget sends
                    Some(Ok(Message::Request(_))) => {}   // daemon never sends requests
                    Some(Ok(Message::Notification(Notification { method, params, .. }))) => {
                        if method == "data" {
                            let Some(p) = params else { continue };
                            let same_session = p
                                .get("session_id")
                                .and_then(|s| s.as_str())
                                .map(|s| s == session_id)
                                .unwrap_or(true);
                            if !same_session {
                                continue;
                            }
                            let Some(b64) = p.get("data").and_then(|s| s.as_str()) else { continue };
                            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else { continue };
                            // Never park forever: the pty's kernel buffer is
                            // tiny (~1KB on macOS), so a stopped tool fills
                            // it almost immediately.
                            match tokio::time::timeout(Duration::from_millis(200), master.write_all(&bytes)).await {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => break Err(CliError::Connection(format!("tether pty: pty master write: {e}"))),
                                Err(_) => {
                                    // A prefix may already be in the kernel
                                    // buffer; don't retry any of it (or the
                                    // rest) — that would duplicate bytes on
                                    // the tool's side.
                                    dropped_write_bytes += bytes.len() as u64;
                                    if write_drop_limiter.ready() {
                                        eprintln!(
                                            "tether: tool not reading {link}; dropped {dropped_write_bytes} bytes"
                                        );
                                        dropped_write_bytes = 0;
                                    }
                                }
                            }
                        } else if method == "device" {
                            if let Some(p) = params {
                                let kind = p.get("kind").and_then(|s| s.as_str()).unwrap_or("?");
                                eprintln!("tether: [device {kind}]");
                            }
                        }
                    }
                }
            }

            _ = termios_tick.tick() => {
                if reassert_raw_if_needed(slave_raw_fd) {
                    eprintln!(
                        "tether: reasserted raw mode on {link} (a tool set cooked/echo mode; binary data would corrupt)"
                    );
                }
            }
        }
    };

    // Best-effort: don't leave an exec'd tool running against a port that's
    // about to disappear (link removal is handled by `PtyLinkGuard` back in
    // `pty_session`).
    if let Some(c) = child.as_mut() {
        if matches!(c.try_wait(), Ok(None)) {
            let _ = c.start_kill();
            let _ = c.wait().await;
        }
    }
    let _ = sink.close().await;
    outcome
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitute_link_placeholder_replaces_all_occurrences() {
        let args = vec!["minicom".to_string(), "-D".to_string(), "{}".to_string()];
        assert_eq!(
            substitute_link_placeholder(&args, "/tmp/x.pty"),
            vec!["minicom", "-D", "/tmp/x.pty"]
        );
        // `{}` embedded inside a larger token is also substituted.
        let args = vec!["--device={}".to_string()];
        assert_eq!(
            substitute_link_placeholder(&args, "/tmp/x.pty"),
            vec!["--device=/tmp/x.pty"]
        );
    }

    #[test]
    fn substitute_link_placeholder_appends_when_no_placeholder() {
        let args = vec!["python3".to_string(), "script.py".to_string()];
        assert_eq!(
            substitute_link_placeholder(&args, "/tmp/x.pty"),
            vec!["python3", "script.py", "/tmp/x.pty"]
        );
    }

    #[test]
    fn default_pty_link_uses_id_and_slot() {
        assert_eq!(default_pty_link("board0", 1), "/tmp/tether-board0-1.pty");
        assert_eq!(default_pty_link("port", 3), "/tmp/tether-port-3.pty");
    }

    #[test]
    fn pid_sidecar_staleness_decision() {
        // Missing/unreadable sidecar: can't tell — caller treats as alive.
        assert_eq!(pid_sidecar_is_stale(None, |_| true), None);
        // Non-numeric contents: also can't tell.
        assert_eq!(pid_sidecar_is_stale(Some("not-a-pid"), |_| true), None);
        // Probe says alive → not stale.
        assert_eq!(pid_sidecar_is_stale(Some("123"), |_| true), Some(false));
        // Probe says gone → stale, safe to reclaim.
        assert_eq!(pid_sidecar_is_stale(Some("123"), |_| false), Some(true));
    }
}
