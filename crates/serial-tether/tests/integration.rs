//! End-to-end integration tests.
//!
//! Each test spawns its own `tetherd` (with a unique UDS path) backed by
//! `socat`-created PTY pair(s), runs the `tether` CLI against it, and
//! asserts on the JSON output / exit code. Daemons and PTY children get
//! cleaned up via Drop guards even if a test panics.
//!
//! Tests run in parallel by default; isolation comes from the per-test
//! socket / PTY paths. If you need to debug, set `TETHERD_LOG=stderr` —
//! the daemon stderr is redirected to /dev/null otherwise.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const TETHERD: &str = env!("CARGO_BIN_EXE_tetherd");
const TETHER: &str = env!("CARGO_BIN_EXE_tether");

static TEST_SEQ: AtomicU32 = AtomicU32::new(0);

fn unique_id() -> u32 {
    TEST_SEQ.fetch_add(1, Ordering::SeqCst)
}

fn unique_socket() -> String {
    format!(
        "/tmp/tetherd-it-{}-{}.sock",
        std::process::id(),
        unique_id()
    )
}

// ---------- PTY helper ----------

/// One end of a socat-created PTY pair. Drop kills socat, releasing both
/// pty endpoints.
struct Pty {
    child: Child,
    pub path: String,
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_pty() -> Pty {
    let stderr_path = format!(
        "/tmp/tetherd-it-socat-{}-{}.log",
        std::process::id(),
        unique_id()
    );
    let stderr_file = std::fs::File::create(&stderr_path).expect("create socat log");
    let child = Command::new("socat")
        .args(["-d", "-d", "pty,raw,echo=0", "pty,raw,echo=0"])
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn socat — is it installed?");

    // socat prints PTY paths to stderr. Poll until we see at least one.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut path: Option<String> = None;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(content) = std::fs::read_to_string(&stderr_path) {
            for line in content.lines() {
                if let Some(idx) = line.find("PTY is ") {
                    let p = line[idx + "PTY is ".len()..].trim();
                    if p.starts_with("/dev/") && p.len() > 5 {
                        path = Some(p.to_string());
                        break;
                    }
                }
            }
            if path.is_some() {
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&stderr_path);
    let path = path.expect("socat to print at least one /dev/pts path within 2s");
    // Tiny grace period for the device node to settle.
    std::thread::sleep(Duration::from_millis(100));
    Pty { child, path }
}

/// Both ends of a socat-created PTY pair. `a` is handed to the daemon as its
/// device; bytes the daemon writes to `a` surface on `b`, so a test can read
/// `b` to observe exactly what reached the wire (and in what order). Drop kills
/// socat, releasing both endpoints.
struct PtyPair {
    child: Child,
    pub a: String,
    pub b: String,
}

impl Drop for PtyPair {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_pty_pair() -> PtyPair {
    let stderr_path = format!(
        "/tmp/tetherd-it-socat2-{}-{}.log",
        std::process::id(),
        unique_id()
    );
    let stderr_file = std::fs::File::create(&stderr_path).expect("create socat log");
    let child = Command::new("socat")
        .args(["-d", "-d", "pty,raw,echo=0", "pty,raw,echo=0"])
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn socat — is it installed?");

    // socat prints both PTY paths to stderr (one "PTY is ..." line each).
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut paths: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(content) = std::fs::read_to_string(&stderr_path) {
            paths.clear();
            for line in content.lines() {
                if let Some(idx) = line.find("PTY is ") {
                    let p = line[idx + "PTY is ".len()..].trim();
                    if p.starts_with("/dev/") && p.len() > 5 {
                        paths.push(p.to_string());
                    }
                }
            }
            if paths.len() >= 2 {
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&stderr_path);
    assert!(paths.len() >= 2, "socat should print two /dev/pts paths within 2s");
    std::thread::sleep(Duration::from_millis(100));
    PtyPair { child, a: paths[0].clone(), b: paths[1].clone() }
}

// ---------- Daemon helper ----------

struct Daemon {
    child: Child,
    pub socket: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Spawn a daemon with the given device specs (each one a `-D <SPEC>`
/// argument: bare path, `id=path`, or `id=path,key=value,...`).
fn spawn_daemon(specs: &[String]) -> Daemon {
    let socket = unique_socket();
    let mut cmd = Command::new(TETHERD);
    cmd.arg("-s").arg(&socket);
    for spec in specs {
        cmd.arg("-D").arg(spec);
    }
    let child = match std::env::var("TETHERD_LOG").as_deref() {
        Ok("stderr") => cmd.stdout(Stdio::null()).stderr(Stdio::inherit()),
        _ => cmd.stdout(Stdio::null()).stderr(Stdio::null()),
    }
    .spawn()
    .expect("spawn tetherd");

    // Wait for the socket to appear (daemon binds it after opening every device).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if Path::new(&socket).exists() {
            // Give it another beat to actually accept connections.
            std::thread::sleep(Duration::from_millis(80));
            return Daemon { child, socket };
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    panic!("tetherd failed to bind {socket} within 5s");
}

/// Like `spawn_daemon`, but lowers the child's `RLIMIT_NOFILE` before exec so
/// tests can cheaply force the daemon into fd exhaustion (EMFILE on
/// `accept()`) without actually opening thousands of connections.
fn spawn_daemon_with_fd_limit(specs: &[String], nofile: u64) -> Daemon {
    use std::os::unix::process::CommandExt;

    let socket = unique_socket();
    let mut cmd = Command::new(TETHERD);
    cmd.arg("-s").arg(&socket);
    for spec in specs {
        cmd.arg("-D").arg(spec);
    }
    match std::env::var("TETHERD_LOG").as_deref() {
        Ok("stderr") => cmd.stdout(Stdio::null()).stderr(Stdio::inherit()),
        _ => cmd.stdout(Stdio::null()).stderr(Stdio::null()),
    };
    // SAFETY: the closure only calls async-signal-safe `setrlimit` between
    // fork and exec, and never touches the parent's memory beyond `nofile`.
    unsafe {
        cmd.pre_exec(move || {
            let lim = libc::rlimit {
                rlim_cur: nofile,
                rlim_max: nofile,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn tetherd with lowered RLIMIT_NOFILE");

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if Path::new(&socket).exists() {
            std::thread::sleep(Duration::from_millis(80));
            return Daemon { child, socket };
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    panic!("tetherd failed to bind {socket} within 5s");
}

// ---------- tether CLI helpers ----------

/// Run `tether -s <daemon> <args...> --json`, expect JSON-parseable stdout.
fn tether_json(d: &Daemon, args: &[&str]) -> serde_json::Value {
    let output = Command::new(TETHER)
        .arg("-s")
        .arg(&d.socket)
        .args(args)
        .arg("--json")
        .output()
        .expect("run tether");
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "tether {args:?} → bad JSON ({e})\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Run `tether -s <daemon> <args...>`. Returns (exit_code, stdout, stderr).
fn tether_exit(d: &Daemon, args: &[&str]) -> (i32, String, String) {
    let (code, stdout, stderr, _elapsed) = tether_exit_timed(d, args);
    (code, stdout, stderr)
}

/// Like `tether_exit`, but also reports how long the invocation took — used to
/// assert that failures return promptly instead of hanging until a timeout.
fn tether_exit_timed(d: &Daemon, args: &[&str]) -> (i32, String, String, Duration) {
    let start = Instant::now();
    let output = Command::new(TETHER)
        .arg("-s")
        .arg(&d.socket)
        .args(args)
        .output()
        .expect("run tether");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        start.elapsed(),
    )
}

// ---------- Tests ----------

#[test]
fn single_device_status_returns_device_info() {
    let pty = spawn_pty();
    let d = spawn_daemon(&[pty.path.clone()]);

    let v = tether_json(&d, &["status"]);
    let device = v.get("device").expect("status.device");
    assert_eq!(
        device.get("path").and_then(|s| s.as_str()),
        Some(pty.path.as_str())
    );
    assert_eq!(device.get("connected").and_then(|b| b.as_bool()), Some(true));

    // Default device should equal the basename-derived id.
    let default = v.get("default_device").and_then(|s| s.as_str()).unwrap();
    assert!(!default.is_empty());

    // The new `devices` array has exactly one entry, matching `device`.
    let devices = v.get("devices").and_then(|d| d.as_array()).unwrap();
    assert_eq!(devices.len(), 1);
}

#[test]
fn multi_device_list_devices_returns_both() {
    let pty_a = spawn_pty();
    let pty_b = spawn_pty();
    let d = spawn_daemon(&[
        format!("board0={}", pty_a.path),
        format!("board1={},baud=9600", pty_b.path),
    ]);

    let v = tether_json(&d, &["list-devices"]);
    let devices = v
        .get("devices")
        .and_then(|x| x.as_array())
        .expect("list-devices.devices array");
    assert_eq!(devices.len(), 2);

    let mut ids: Vec<&str> = devices
        .iter()
        .map(|d| d.get("id").and_then(|s| s.as_str()).unwrap_or(""))
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["board0", "board1"]);

    // default_device is the first -D (board0).
    assert_eq!(
        v.get("default_device").and_then(|s| s.as_str()),
        Some("board0")
    );

    // Per-device baud override took effect.
    let board1 = devices
        .iter()
        .find(|d| d.get("id").and_then(|s| s.as_str()) == Some("board1"))
        .unwrap();
    assert_eq!(
        board1.get("baud").and_then(|n| n.as_u64()),
        Some(9600),
        "board1 should have baud=9600 from -D inline override"
    );
}

#[test]
fn multi_device_ambiguous_returns_32015() {
    let pty_a = spawn_pty();
    let pty_b = spawn_pty();
    let d = spawn_daemon(&[
        format!("board0={}", pty_a.path),
        format!("board1={}", pty_b.path),
    ]);

    // `break` requires a device target; without --device, multi-device
    // daemons return AmbiguousDevice (-32015).
    let (code, _stdout, stderr) = tether_exit(&d, &["break"]);
    assert_ne!(code, 0, "expected non-zero exit");
    assert!(
        stderr.contains("-32015") || stderr.contains("ambiguous"),
        "expected ambiguous-device error, got stderr: {stderr}"
    );

    // With explicit --device it should succeed (or fail with Unsupported,
    // which is a different test). Just verify the AmbiguousDevice path is
    // gone.
    let (_, _, stderr2) = tether_exit(&d, &["-d", "board0", "break"]);
    assert!(
        !stderr2.contains("-32015"),
        "AmbiguousDevice should not fire when --device is given"
    );
}

#[test]
fn tio_control_on_pty_returns_unsupported() {
    let pty = spawn_pty();
    let d = spawn_daemon(&[pty.path.clone()]);

    // A PTY has no modem lines, so these must fail rather than pretend. How
    // depends on the platform: macOS PTYs reject the baud ioctl and land on
    // the Fd backend, which answers -32007 unsupported_serial_op. Linux PTYs
    // open as a regular tty, so the ioctl itself fails with ENOTTY — except
    // BREAK, which Linux accepts on a PTY as a no-op.
    let linux = cfg!(target_os = "linux");
    let mut subs = vec![vec!["dtr", "on"], vec!["rts", "on"], vec!["lines"]];
    if !linux {
        subs.push(vec!["break"]);
    }
    for sub in subs {
        let (code, _stdout, stderr) = tether_exit(&d, &sub);
        assert_ne!(code, 0, "tether {sub:?} should fail on PTY");
        assert!(
            stderr.contains("-32007")
                || stderr.contains("unsupported")
                || (linux && (stderr.contains("Not a typewriter") || stderr.contains("Inappropriate ioctl"))),
            "tether {sub:?} → expected an unsupported-operation error, got: {stderr}"
        );
    }
}

#[test]
fn disconnect_connect_cycle_toggles_explicit_flag() {
    let pty = spawn_pty();
    let d = spawn_daemon(&[pty.path.clone()]);

    // Initial state.
    let v = tether_json(&d, &["list-devices"]);
    let dev = &v["devices"][0];
    assert_eq!(dev["connected"].as_bool(), Some(true));
    assert_eq!(dev["explicitly_disconnected"].as_bool(), Some(false));

    // Disconnect.
    let _ = tether_json(&d, &["disconnect"]);
    std::thread::sleep(Duration::from_millis(250));

    let v = tether_json(&d, &["list-devices"]);
    let dev = &v["devices"][0];
    assert_eq!(
        dev["explicitly_disconnected"].as_bool(),
        Some(true),
        "after disconnect, explicitly_disconnected should be true"
    );
    assert_eq!(
        dev["connected"].as_bool(),
        Some(false),
        "after disconnect, connected should be false"
    );

    // Connect.
    let _ = tether_json(&d, &["connect"]);
    std::thread::sleep(Duration::from_millis(400));

    let v = tether_json(&d, &["list-devices"]);
    let dev = &v["devices"][0];
    assert_eq!(
        dev["explicitly_disconnected"].as_bool(),
        Some(false),
        "after connect, explicitly_disconnected should clear"
    );
    assert_eq!(
        dev["connected"].as_bool(),
        Some(true),
        "after connect, port should be reopened"
    );
}

#[test]
fn path_shorthand_no_dash_d_required() {
    // `tether /dev/<pty> status` should auto-spawn an embedded daemon and
    // succeed without requiring `-D` from the user.
    let pty = spawn_pty();

    let output = Command::new(TETHER)
        .arg(&pty.path)
        .arg("status")
        .arg("--json")
        .output()
        .expect("run tether <PATH> status");

    assert!(
        output.status.success(),
        "tether {} status failed (code {:?})\nstderr:\n{}",
        pty.path,
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&output.stdout))
        .expect("status output is valid JSON");
    let device = v.get("device").expect("status.device");
    assert_eq!(
        device.get("path").and_then(|s| s.as_str()),
        Some(pty.path.as_str())
    );
    assert_eq!(device.get("connected").and_then(|b| b.as_bool()), Some(true));
}

#[test]
fn standalone_redirects_to_existing_daemon() {
    // Simulates the AI-agent footgun: a long-lived `tetherd` is already
    // managing a device, then someone invokes `tether -D <PATH>` (or the
    // bare-path shorthand). Without auto-redirect, two daemons would race
    // for the port. With auto-redirect we expect the second invocation to
    // attach to the existing daemon as a client and pick up the right
    // device_id automatically.
    let pty = spawn_pty();
    let d = spawn_daemon(&[format!("board0={}", pty.path)]);

    let output = Command::new(TETHER)
        .arg("-D")
        .arg(&pty.path)
        .arg("status")
        .arg("--json")
        .output()
        .expect("run tether -D <PATH> status");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "tether -D <existing> status failed:\nstderr:\n{stderr}"
    );

    // The friendly redirect message landed.
    assert!(
        stderr.contains("already managed") && stderr.contains("attaching as a client"),
        "expected redirect message, got stderr:\n{stderr}"
    );

    // It actually connected to OUR daemon (board0 in id), not a freshly
    // spawned one (which would have used the basename `ttysNNN` instead).
    let v: serde_json::Value =
        serde_json::from_str(&stdout).expect("status output is valid JSON");
    assert_eq!(
        v.get("default_device").and_then(|s| s.as_str()),
        Some("board0"),
        "should have routed to existing daemon (default_device=board0), got: {v}"
    );

    // Sanity: the existing daemon is still alive and reachable directly.
    let v2 = tether_json(&d, &["status"]);
    assert_eq!(
        v2.get("default_device").and_then(|s| s.as_str()),
        Some("board0")
    );
}

#[test]
fn standalone_with_tcp_exposes_remote_attachable_listener() {
    // `tether <PATH> --tcp=127.0.0.1:<port> --auth-token <token> status`
    // should: spawn an embedded daemon, bind the TCP listener, succeed the
    // status RPC, and print the listener info on stderr so a remote
    // attacher can find it. We also verify a separate `tether -s
    // tcp://...` client can attach to the same daemon while it's running.
    let pty = spawn_pty();
    // Pick a port unlikely to collide with whatever else is running.
    let port: u16 = 5559 + (std::process::id() % 100) as u16;
    let bind = format!("127.0.0.1:{port}");
    let token = "it-token";

    // Run a longer-living client (`tail` blocks reading the buffer) so
    // the embedded daemon stays up while we attach from a second client.
    let mut tail = Command::new(TETHER)
        .arg(&pty.path)
        .arg(format!("--tcp={bind}"))
        .arg("--auth-token").arg(token)
        .arg("tail")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tether --tcp tail");

    // The embedded daemon has to spawn, open the PTY, bind the UDS,
    // bind TCP, accept hello + status. CI under load can take >800ms.
    // Poll-and-retry instead of a fixed sleep so the test stays fast
    // when the host is idle and tolerant when it's not.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut out = None;
    while Instant::now() < deadline {
        let attempt = Command::new(TETHER)
            .arg("-s").arg(format!("tcp://{bind}"))
            .arg("--auth-token").arg(token)
            .arg("status")
            .arg("--json")
            .output()
            .expect("run remote-style status");
        if attempt.status.success() {
            out = Some(attempt);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = out.unwrap_or_else(|| {
        panic!("remote-style status never succeeded within 5s — TCP listener didn't come up");
    });

    // Tear down. We have to clean up both the shell client (`tail`) and
    // its grandchild `tetherd` (the embedded daemon). Rust default
    // signal handling means a SIGTERM to `tether` just terminates the
    // process without unwinding — `DaemonGuard::drop` never runs and the
    // grandchild leaks, polluting later test runs.
    //
    // Strategy:
    //   1. SIGKILL the client. We don't care if it unwinds; we'll reap
    //      the grandchild ourselves below.
    //   2. Find any `tetherd` process tagged with our PTY path and
    //      SIGTERM it directly (matching by `-D <pty.path>` is unique
    //      to this test instance — socat hands out fresh /dev/ttysNNN
    //      per spawn).
    let _ = tail.kill();
    let _ = tail.wait();

    let _ = Command::new("pkill")
        .args(["-TERM", "-f", &format!("tetherd -D {}", pty.path)])
        .status();
    // Brief grace period for the daemon to honor SIGTERM and unlink its
    // UDS socket. Followed by SIGKILL as a paranoid backstop.
    std::thread::sleep(Duration::from_millis(300));
    let _ = Command::new("pkill")
        .args(["-KILL", "-f", &format!("tetherd -D {}", pty.path)])
        .status();

    assert!(
        out.status.success(),
        "remote-style status failed:\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout))
            .expect("status JSON parses");
    assert_eq!(
        v["device"]["path"].as_str(),
        Some(pty.path.as_str()),
        "remote client should see the embedded daemon's device"
    );
    assert_eq!(v["device"]["connected"].as_bool(), Some(true));
}

#[test]
fn pipelined_sends_reach_the_wire_in_order() {
    // Regression test for the concurrent-dispatch reorder bug: the daemon used
    // to spawn every request on its own task, so a burst of `send`s on a single
    // connection (a pasted block, or an agent pipelining commands) raced at the
    // device writer and reached the wire out of order — observed as a rotated /
    // garbled command line. Here we fire N sends back-to-back on ONE connection
    // without waiting for replies, then read the far PTY end and assert the
    // bytes arrived in exactly the order they were issued.
    use base64::Engine as _;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;

    let pair = spawn_pty_pair();
    let d = spawn_daemon(&[pair.a.clone()]);

    // Reader thread on the far PTY end — collects whatever the daemon writes.
    let dev_end = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pair.b)
        .expect("open far pty end");
    let (bytes_tx, bytes_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut f = dev_end;
        let mut buf = [0u8; 4096];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if bytes_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut w = UnixStream::connect(&d.socket).expect("connect uds");
    let mut r = BufReader::new(w.try_clone().expect("clone uds"));

    fn write_req(s: &mut UnixStream, id: i64, method: &str, params: serde_json::Value) {
        let req = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        s.write_all(&line).unwrap();
        s.flush().unwrap();
    }
    fn read_result(r: &mut impl BufRead, id: i64) -> serde_json::Value {
        let mut line = String::new();
        loop {
            line.clear();
            let n = r.read_line(&mut line).expect("read line");
            assert!(n > 0, "eof before response id {id}");
            let v: serde_json::Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(|x| x.as_i64()) == Some(id) {
                if let Some(res) = v.get("result") {
                    return res.clone();
                }
                panic!("error response for id {id}: {v}");
            }
            // ignore notifications / unrelated ids
        }
    }

    // hello + attach (rw) to get a session.
    write_req(
        &mut w,
        1,
        "hello",
        serde_json::json!({
            "protocol_version": "1",
            "client": {"name": "it", "version": "0", "kind": "agent"}
        }),
    );
    let _ = read_result(&mut r, 1);
    write_req(&mut w, 2, "attach", serde_json::json!({"mode": "rw", "replay": "now"}));
    let session_id = read_result(&mut r, 2)["session_id"]
        .as_str()
        .expect("attach returns session_id")
        .to_string();

    // Fire N distinct 4-byte chunks back-to-back, NOT reading replies between
    // them, so multiple requests are in flight on the one connection at once.
    const N: usize = 64;
    let mut expected: Vec<u8> = Vec::with_capacity(N * 4);
    for i in 0..N {
        let token = format!("{i:04}");
        expected.extend_from_slice(token.as_bytes());
        let b64 = base64::engine::general_purpose::STANDARD.encode(token.as_bytes());
        write_req(
            &mut w,
            100 + i as i64,
            "send",
            serde_json::json!({"session_id": session_id, "data": b64}),
        );
    }

    // Drain the far end until we've seen every byte (or time out).
    let mut got: Vec<u8> = Vec::with_capacity(N * 4);
    let deadline = Instant::now() + Duration::from_secs(5);
    while got.len() < expected.len() && Instant::now() < deadline {
        match bytes_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(chunk) => got.extend_from_slice(&chunk),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }

    assert_eq!(
        String::from_utf8_lossy(&got),
        String::from_utf8_lossy(&expected),
        "pipelined sends must reach the wire in issue order (no reordering)"
    );
}

/// Spawn a crude POSIX-shell emulator on the far PTY end so `tether exec` has
/// something to talk to. For each line the daemon writes (the wrapped command,
/// terminated by CR), it writes back: the terminal echo of that line, one line
/// of canned output, then the synthesized end-marker line (`TETHEREXEC<tag>=N`)
/// that `exec` greps for. The exit code is 7 when the command mentions `FAIL`,
/// else 0 — enough to test status passthrough. The thread runs until the PTY
/// closes.
fn spawn_fake_shell(path: &str) {
    use std::io::{Read, Write};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open far pty end for fake shell");
    std::thread::spawn(move || {
        let mut f = f;
        let mut buf = [0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            for &b in &buf[..n] {
                if b == b'\r' || b == b'\n' {
                    if line.is_empty() {
                        continue;
                    }
                    let cmd = String::from_utf8_lossy(&line).to_string();
                    line.clear();
                    // Terminal echo of the submitted line.
                    let mut out = format!("{cmd}\r\n");
                    // Synthesize what the wrapped command prints: the begin
                    // marker, one line of canned output, then the end marker
                    // with the exit code — recovering the tag from the typed
                    // begin marker (strip its `""`).
                    let needle = "TETHEREXECBE\"\"G";
                    if let Some(idx) = cmd.find(needle) {
                        let after = &cmd[idx + needle.len()..];
                        if after.len() >= 12 {
                            let tag = &after[..12];
                            let code = if cmd.contains("FAIL") { 7 } else { 0 };
                            out.push_str(&format!("TETHEREXECBEG{tag}\r\n"));
                            out.push_str("tether-exec-output\r\n");
                            out.push_str(&format!("TETHEREXECEND{tag}={code}\r\n"));
                        }
                    }
                    let _ = f.write_all(out.as_bytes());
                    let _ = f.flush();
                } else {
                    line.push(b);
                }
            }
        }
    });
}

/// Parse an `echo "..."`-style segment, returning its argument with shell
/// double-quotes removed (so `"BE""G"` concatenates to `BEG`, matching hush).
/// `None` if the segment isn't an `echo`.
fn parse_echo(seg: &str) -> Option<String> {
    if seg == "echo" {
        return Some(String::new());
    }
    let rest = seg.strip_prefix("echo ")?;
    Some(rest.trim().replace('"', ""))
}

/// True if the segment is a bare `name=value` assignment (a valid identifier
/// before `=`). U-Boot hush has no standalone assignment, so it treats these
/// as commands — the exact trap that broke the old `__trc=$?` wrapper.
fn is_assignment(seg: &str) -> bool {
    match seg.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    }
}

/// Evaluate one hush-style command line (segments split on `;`), returning the
/// wire output and the resulting `$?`. Models the three behaviours that matter:
/// `$?` is expanded (using the status *before* each segment runs), bare
/// assignments are `Unknown command`, and undefined `$vars` stay literal.
fn uboot_eval(line: &str, start_status: i64) -> (String, i64) {
    let mut out = String::new();
    let mut status = start_status;
    for seg in line.split(';') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        // Only `$?` is expanded; any other `$var` is left literal (like hush).
        let expanded = seg.replace("$?", &status.to_string());
        if let Some(arg) = parse_echo(&expanded) {
            out.push_str(&arg);
            out.push_str("\r\n");
            status = 0;
        } else if is_assignment(&expanded) {
            out.push_str(&format!("Unknown command '{expanded}' - try 'help'\r\n"));
            status = 1;
        } else {
            // Any other command: canned output, nonzero iff it mentions FAIL.
            out.push_str("tether-exec-output\r\n");
            status = if seg.contains("FAIL") { 7 } else { 0 };
        }
    }
    (out, status)
}

/// Spawn a crude U-Boot *hush* emulator on the far PTY end. Models the traps
/// from docs/EXEC_NONPOSIX_SHELLS.md so `tether exec`/`run` can be exercised
/// against a non-POSIX console:
///   - expands `$?` (hush does), so the unified wrapper reports a numeric status;
///   - treats a bare `name=value` as `Unknown command` (this broke `__trc=$?`);
///   - leaves an undefined `$var` literal in echo output;
///   - repeats the previous command line on an *empty* line (the CRLF
///     double-execution trap: CR runs the line, the trailing LF repeats it).
///
/// Every executed line is preceded on the wire by `UEXEC<n>` (a monotonic
/// execution counter) so tests can count executions, and followed by a `=> `
/// prompt so `run` has something to match.
fn spawn_fake_uboot(path: &str) {
    use std::io::{Read, Write};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open far pty end for fake u-boot");
    std::thread::spawn(move || {
        let mut f = f;
        let mut buf = [0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
        let mut last_status: i64 = 0;
        let mut last_line = String::new();
        let mut exec_count: u64 = 0;
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\r' || b == b'\n' {
                    let raw = String::from_utf8_lossy(&line).to_string();
                    line.clear();
                    // Empty line → repeat the previous command (U-Boot CLI).
                    let cmd_line = if raw.trim().is_empty() {
                        if last_line.is_empty() {
                            continue;
                        }
                        last_line.clone()
                    } else {
                        last_line = raw.clone();
                        raw
                    };
                    exec_count += 1;
                    let mut out = format!("UEXEC{exec_count}\r\n");
                    // Terminal echo of the submitted line.
                    out.push_str(&cmd_line);
                    out.push_str("\r\n");
                    let (eval, status) = uboot_eval(&cmd_line, last_status);
                    out.push_str(&eval);
                    last_status = status;
                    // A prompt, no trailing newline, like a real console.
                    out.push_str("=> ");
                    let _ = f.write_all(out.as_bytes());
                    let _ = f.flush();
                } else {
                    line.push(b);
                }
            }
        }
    });
}

/// Spawn a shell emulator that runs commands but never expands `$?` — it echoes
/// the end marker with a *literal* `$?` (`TETHEREXECEND<tag>=$?`). Used to prove
/// the client reports an unknown status (exit_code null / exit 8) promptly
/// instead of hanging until the timeout.
fn spawn_fake_no_status(path: &str) {
    use std::io::{Read, Write};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open far pty end for fake no-status shell");
    std::thread::spawn(move || {
        let mut f = f;
        let mut buf = [0u8; 4096];
        let mut line: Vec<u8> = Vec::new();
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                if b == b'\r' || b == b'\n' {
                    if line.is_empty() {
                        continue;
                    }
                    let cmd = String::from_utf8_lossy(&line).to_string();
                    line.clear();
                    let mut out = format!("{cmd}\r\n");
                    let needle = "TETHEREXECBE\"\"G";
                    if let Some(idx) = cmd.find(needle) {
                        let after = &cmd[idx + needle.len()..];
                        if after.len() >= 12 {
                            let tag = &after[..12];
                            out.push_str(&format!("TETHEREXECBEG{tag}\r\n"));
                            out.push_str("tether-exec-output\r\n");
                            // Literal `$?` — the shell didn't expand it.
                            out.push_str(&format!("TETHEREXECEND{tag}=$?\r\n"));
                        }
                    }
                    let _ = f.write_all(out.as_bytes());
                    let _ = f.flush();
                } else {
                    line.push(b);
                }
            }
        }
    });
}

/// Spawn a NuttX NSH emulator on the far PTY end, modelled on NuttX 12.12 built
/// with `CONFIG_LINE_MAX=64` and without `CONFIG_NSH_ARGCAT`:
///   - echoes input as it reads it and runs the line as soon as 63 characters
///     are in, newline or not;
///   - expands `$?` only when it is a whole argument, and only to 0 or 1;
///   - prints `ESC [K` after the prompt. It goes out in two writes with a pause
///     in between, so a `run` queued behind another one starts mid-escape.
fn spawn_fake_nsh(path: &str) {
    use std::io::{Read, Write};
    const LINE_MAX: usize = 64;
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open far pty end for fake nsh");

    fn eval(line: &str, failed: &mut bool) -> String {
        let mut out = String::new();
        for seg in line.split(';') {
            let args: Vec<String> = seg
                .split_whitespace()
                .map(|a| match a {
                    "$?" => (*failed as u8).to_string(),
                    _ => a.replace('"', ""),
                })
                .collect();
            let Some(cmd) = args.first() else { continue };
            *failed = false;
            match cmd.as_str() {
                "echo" => out.push_str(&format!("{}\r\n", args[1..].join(" "))),
                "true" | "slow" => {}
                _ => {
                    *failed = true;
                    out.push_str(&format!("nsh: {cmd}: command not found\r\n"));
                }
            }
        }
        out
    }

    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut line = String::new();
        let mut failed = false;
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &b in &buf[..n] {
                let end_of_line = b == b'\r';
                if !end_of_line {
                    line.push(b as char);
                    let _ = f.write_all(&[b]);
                    if line.len() < LINE_MAX - 1 {
                        continue;
                    }
                }
                let mut out = String::new();
                if end_of_line {
                    out.push_str("\r\n");
                }
                if line == "slow" {
                    // Long enough to push the prompt out of sight, then busy.
                    let _ = f.write_all("\r\nworking".repeat(600).as_bytes());
                    std::thread::sleep(Duration::from_millis(1200));
                }
                out.push_str(&eval(&line, &mut failed));
                line.clear();
                out.push_str("nsh> \x1b");
                let _ = f.write_all(out.as_bytes());
                std::thread::sleep(Duration::from_millis(15));
                let _ = f.write_all(b"[K");
            }
        }
    });
}

/// A monitor with a `mon> ` prompt and no shell behind it: echoes the line and
/// prints `ran <line>`. `hang` prints PANIC and never returns to the prompt.
fn spawn_fake_monitor(path: &str) {
    use std::io::{Read, Write};
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    std::thread::spawn(move || {
        let mut line = String::new();
        let mut b = [0u8; 1];
        while matches!(f.read(&mut b), Ok(1)) {
            if b[0] != b'\r' {
                line.push(b[0] as char);
                continue;
            }
            let out = match line.as_str() {
                "" => "\r\n\x1b[32mmon> \x1b[0m".to_string(),
                "hang" => "hang\r\nPANIC\r\n".to_string(),
                _ => format!("{line}\r\nran {line}\r\nmon> "),
            };
            line.clear();
            let _ = f.write_all(out.as_bytes());
        }
    });
}

#[test]
fn concurrent_runs_do_not_leak_the_echo() {
    // Each `run` ends at the prompt, and the next one in the queue starts
    // before the `[K` half of the prompt's escape sequence has arrived.
    let pair = spawn_pty_pair();
    spawn_fake_nsh(&pair.b);
    let d = spawn_daemon(&[format!("nx={},prompt=nsh> ,newline=cr", pair.a)]);

    std::thread::scope(|s| {
        for i in 0..8 {
            let d = &d;
            s.spawn(move || {
                let (code, out, err) =
                    tether_exit(d, &["-d", "nx", "run", &format!("echo t{i}")]);
                assert_eq!(code, 0, "run {i} failed:\n{err}");
                assert_eq!(out, format!("t{i}\r\n"), "run {i} leaked something");
            });
        }
    });
}

#[test]
fn exec_works_on_nsh() {
    let pair = spawn_pty_pair();
    spawn_fake_nsh(&pair.b);
    // shell=nsh supplies the prompt and the line terminator.
    let d = spawn_daemon(&[format!("nx={},shell=nsh", pair.a)]);

    let (code, out, err) = tether_exit(&d, &["-d", "nx", "exec", "echo hi"]);
    assert_eq!((code, out.as_str()), (0, "hi\r\n"), "stderr:\n{err}");

    // No output at all.
    let (code, out, err) = tether_exit(&d, &["-d", "nx", "exec", "true"]);
    assert_eq!((code, out.as_str()), (0, ""), "stderr:\n{err}");

    // A failing command, and a line that only just fits NSH's limit.
    let (code, out, _) = tether_exit(&d, &["-d", "nx", "exec", "nosuch"]);
    assert_eq!((code, out.as_str()), (1, "nsh: nosuch: command not found\r\n"));
    let long = "x".repeat(57);
    let v = tether_json(&d, &["-d", "nx", "exec", &format!("echo {long}")]);
    assert_eq!(v["exit_code"], 0, "{v}");
    assert_eq!(v["output"], format!("{long}\r\n"), "{v}");

    // `run` picks up the same defaults.
    let (code, out, err) = tether_exit(&d, &["-d", "nx", "run", "echo hi"]);
    assert_eq!((code, out.as_str()), (0, "hi\r\n"), "stderr:\n{err}");
}

#[test]
fn concurrent_execs_on_nsh_keep_outputs_apart() {
    let pair = spawn_pty_pair();
    spawn_fake_nsh(&pair.b);
    let d = spawn_daemon(&[format!("nx={},shell=nsh", pair.a)]);

    std::thread::scope(|s| {
        for i in 0..6 {
            let d = &d;
            s.spawn(move || {
                let (code, out, err) =
                    tether_exit(d, &["-d", "nx", "exec", &format!("echo t{i}")]);
                assert_eq!((code, out), (0, format!("t{i}\r\n")), "stderr:\n{err}");
            });
        }
    });
}

#[test]
fn nsh_is_recognised_without_configuration() {
    let pair = spawn_pty_pair();
    spawn_fake_nsh(&pair.b);
    let d = spawn_daemon(&[format!("nx={}", pair.a)]);

    // The very first command: the board hasn't printed anything yet.
    let (code, out, err) = tether_exit(&d, &["exec", "echo hi"]);
    assert_eq!((code, out.as_str()), (0, "hi\r\n"), "stderr:\n{err}");
    let (code, out, _) = tether_exit(&d, &["exec", "nosuch"]);
    assert_eq!((code, out.as_str()), (1, "nsh: nosuch: command not found\r\n"));
    // `run` finds the prompt and the line ending too.
    let (code, out, err) = tether_exit(&d, &["run", "echo hi"]);
    assert_eq!((code, out.as_str()), (0, "hi\r\n"), "stderr:\n{err}");

    let v = tether_json(&d, &["list-devices"]);
    assert_eq!(v["devices"][0]["shell"], "posix", "the configured value must not change");
    assert_eq!(v["devices"][0]["detected_shell"], "nsh");
    assert_eq!(v["devices"][0]["detected_prompt"], "nsh> ");
}

#[test]
fn a_long_command_does_not_hide_what_the_console_is() {
    let pair = spawn_pty_pair();
    spawn_fake_nsh(&pair.b);
    let d = spawn_daemon(&[format!("nx={}", pair.a)]);
    std::thread::scope(|s| {
        let slow = s.spawn(|| tether_exit(&d, &["exec", "slow"]));
        std::thread::sleep(Duration::from_millis(600));
        let v = tether_json(&d, &["list-devices"]);
        assert_eq!(v["devices"][0]["detected_shell"], "nsh", "{v}");
        // Queued behind it, and still framed to fit NSH's line limit.
        let (code, out, err) = tether_exit(&d, &["exec", "echo queued"]);
        assert_eq!((code, out.as_str()), (0, "queued\r\n"), "stderr:\n{err}");
        assert_eq!(slow.join().unwrap().0, 0);
    });
}

#[test]
fn exec_works_at_a_plain_prompt() {
    // Recognised, and declared.
    for settings in ["", ",shell=none,prompt=mon> "] {
        // A new pair each time: a killed daemon leaves its exclusive claim on
        // the PTY, and opening it again then fails with EBUSY (except for root).
        let pair = spawn_pty_pair();
        spawn_fake_monitor(&pair.b);
        let spec = format!("m={}{settings}", pair.a);
        let d = spawn_daemon(&[spec]);
        let (code, out, err) = tether_exit(&d, &["exec", "help"]);
        assert_eq!((code, out.as_str()), (8, "ran help\r\n"), "stderr:\n{err}");
        let v = tether_json(&d, &["exec", "help"]);
        assert_eq!(v["output"], "ran help\r\n");
        assert!(v["exit_code"].is_null() && v.get("error").is_none(), "{v}");
        // The prompt comes without its colours, so it can be used as a pattern.
        assert_eq!(tether_json(&d, &["sync"])["prompt_candidate"], "mon> ");
    }
}

#[test]
fn timeouts_hand_back_what_the_device_printed() {
    let pair = spawn_pty_pair();
    spawn_fake_monitor(&pair.b);
    let d = spawn_daemon(&[format!("m={}", pair.a)]);
    let args = ["run", "boot", "-u", "never", "--newline", "cr", "--timeout-ms", "400"];

    let (code, out, err) = tether_exit(&d, &args);
    assert_eq!((code, out.as_str()), (124, "ran boot\r\nmon> \n"), "stderr:\n{err}");
    assert!(err.contains("timeout after 400ms"), "{err}");
    let v = tether_json(&d, &args);
    assert_eq!(v["error"], "timeout");
    assert_eq!(v["output"], "ran boot\r\nmon> ");

    // `exec`: the same, minus its own markers.
    let v = tether_json(&d, &["exec", "hang", "--timeout-ms", "400"]);
    assert_eq!((&v["error"], &v["output"]), (&"timeout".into(), &"PANIC\r\n".into()), "{v}");

    let (_, _, err) = tether_exit(&d, &["run", "x", "-u", "never", "--timeout-ms", "100"]);
    assert!(err.contains("--newline cr"), "should point out the missing Enter: {err}");
}

#[test]
fn log_and_from_seq_read_what_already_arrived() {
    let pair = spawn_pty_pair();
    spawn_fake_monitor(&pair.b);
    let d = spawn_daemon(&[format!("m={}", pair.a)]);
    let sent = tether_json(&d, &["send", "one", "--newline", "cr"]);
    std::thread::sleep(Duration::from_millis(300));

    // The reply came before `expect` started.
    let seq = sent["sent_at_seq"].to_string();
    let v = tether_json(&d, &["expect", "ran one", "--from-seq", &seq]);
    assert_eq!(v["matched"], true, "{v}");

    let v = tether_json(&d, &["log"]);
    assert_eq!(v["output"], "one\r\nran one\r\nmon> ");
    assert_eq!(v["truncated"], false);
    let (code, out, _) = tether_exit(&d, &["log", "-n", "2"]);
    assert_eq!((code, out.as_str()), (0, "ran one\r\nmon> \n"));

    // Only what is new since then.
    tether_exit(&d, &["exec", "two"]);
    let v = tether_json(&d, &["log", "--from-seq", &v["end_seq"].to_string()]);
    assert_eq!(v["output"], "two\r\nran two\r\nmon> ");
}

#[test]
fn a_private_daemon_is_found_by_device_id() {
    // No -s and nobody at /tmp/tetherd.sock: what an agent sees when a person
    // has `tether /dev/ttyUSB0` open.
    let pair = spawn_pty_pair();
    spawn_fake_monitor(&pair.b);
    let id = format!("join{}", std::process::id());
    let _d = spawn_daemon(&[format!("{id}={}", pair.a)]);
    let tether = |args: &[&str], dev: &str| {
        let out = Command::new(TETHER).args(args).env("TETHER_DEVICE", dev).output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    assert_eq!(tether(&["-d", &id, "exec", "hi"], ""), (Some(8), "ran hi\r\n".into()));
    assert_eq!(tether(&["exec", "hi"], &id), (Some(8), "ran hi\r\n".into()));
}

#[test]
fn a_second_daemon_leaves_the_first_ones_socket_alone() {
    let (a, b) = (spawn_pty(), spawn_pty());
    let mut d = spawn_daemon(std::slice::from_ref(&a.path));
    let second = Command::new(TETHERD).args(["-s", &d.socket, "-D", &b.path]).output().unwrap();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("already listening"));
    assert_eq!(tether_exit(&d, &["status"]).0, 0);

    // And it cleans up after itself on SIGTERM.
    unsafe { libc::kill(d.child.id() as i32, libc::SIGTERM) };
    d.child.wait().unwrap();
    assert!(!Path::new(&d.socket).exists());
}

#[test]
fn shell_ends_with_the_daemon_and_reports_lost_input() {
    use std::io::{BufRead, BufReader, Write};
    let pair = spawn_pty_pair();
    let mut d = spawn_daemon(&[pair.a.clone()]);
    let mut shell = Command::new(TETHER)
        .args(["-s", &d.socket, "shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut keys = shell.stdin.take().unwrap();
    let mut notes = BufReader::new(shell.stderr.take().unwrap()).lines();

    let mut locker = Command::new(TETHER)
        .args(["-s", &d.socket, "pty", "--lock", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(locker.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    keys.write_all(b"ls\r").unwrap();
    let note = notes.by_ref().map(|l| l.unwrap()).find(|l| !l.trim().is_empty()).unwrap();
    assert!(note.contains("not sent") && note.contains("locked"), "{note}");

    d.child.kill().unwrap();
    d.child.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(s) = shell.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < deadline, "shell still running without a daemon");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(3));
    let _ = locker.wait();
}

#[test]
fn exec_captures_output_and_zero_exit() {
    // `tether exec` should run a command on the (emulated) device shell, print
    // only the command's output, and exit 0.
    let pair = spawn_pty_pair();
    spawn_fake_shell(&pair.b);
    let d = spawn_daemon(&[pair.a.clone()]);

    let (code, stdout, stderr) = tether_exit(&d, &["exec", "echo hi"]);
    assert_eq!(code, 0, "exec should exit 0\nstderr:\n{stderr}");
    assert!(
        stdout.contains("tether-exec-output"),
        "exec stdout should carry the command output, got:\n{stdout}"
    );
    // The echoed command line must be stripped — no marker scaffolding leaks.
    assert!(
        !stdout.contains("TETHEREXEC") && !stdout.contains("__trc"),
        "exec stdout leaked marker/scaffolding:\n{stdout}"
    );
}

#[test]
fn exec_mirrors_nonzero_exit_and_json_shape() {
    // A failing device command propagates its status, and --json exposes
    // {output, exit_code}.
    let pair = spawn_pty_pair();
    spawn_fake_shell(&pair.b);
    let d = spawn_daemon(&[pair.a.clone()]);

    let (code, _stdout, stderr) = tether_exit(&d, &["exec", "do FAIL now"]);
    assert_eq!(code, 7, "exec should mirror the device exit code\nstderr:\n{stderr}");

    let v = tether_json(&d, &["exec", "do FAIL now"]);
    assert_eq!(v.get("exit_code").and_then(|n| n.as_u64()), Some(7));
    assert!(
        v.get("output")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .contains("tether-exec-output"),
        "exec --json should include decoded output, got: {v}"
    );
}

#[test]
fn exec_unified_wrapper_works_on_uboot() {
    // The unified wrapper (no `__trc=$?`) runs on a hush-style U-Boot console
    // and reports a numeric status, because `$?` is expanded inside the echo.
    let pair = spawn_pty_pair();
    spawn_fake_uboot(&pair.b);
    let d = spawn_daemon(&[format!("ub={},shell=uboot,prompt==> ", pair.a)]);

    let (code, stdout, stderr) = tether_exit(&d, &["-d", "ub", "exec", "echo hi"]);
    assert_eq!(code, 0, "exec should exit 0 on hush U-Boot\nstderr:\n{stderr}");
    assert!(
        stdout.contains("hi"),
        "exec stdout should carry the command output, got:\n{stdout}"
    );
    // No scaffolding leaks, and crucially no `__trc` (dropped by the unify fix).
    assert!(
        !stdout.contains("TETHEREXEC") && !stdout.contains("__trc"),
        "exec stdout leaked marker/scaffolding:\n{stdout}"
    );
    assert!(
        !stdout.contains("Unknown command"),
        "the unified wrapper must not trip U-Boot's `Unknown command`:\n{stdout}"
    );
}

#[test]
fn exec_mirrors_status_on_uboot() {
    // Status passthrough works on U-Boot too: `$?` expands to the command's
    // real exit code, and --json exposes it as a number (never null here).
    let pair = spawn_pty_pair();
    spawn_fake_uboot(&pair.b);
    let d = spawn_daemon(&[format!("ub={},shell=uboot", pair.a)]);

    let (code, _out, stderr) = tether_exit(&d, &["-d", "ub", "exec", "do FAIL"]);
    assert_eq!(code, 7, "exec should mirror the device status\nstderr:\n{stderr}");

    let v = tether_json(&d, &["-d", "ub", "exec", "runit"]);
    assert_eq!(
        v.get("exit_code").and_then(|n| n.as_u64()),
        Some(0),
        "hush expands $? to a numeric status: {v}"
    );
}

#[test]
fn exec_unknown_status_is_null_and_fast() {
    // A shell that leaves `$?` literal yields exit_code:null (never a fabricated
    // 0) and exits 8 — and does so promptly, without waiting for the timeout.
    let pair = spawn_pty_pair();
    spawn_fake_no_status(&pair.b);
    let d = spawn_daemon(std::slice::from_ref(&pair.a));

    let (code, stdout, stderr, elapsed) =
        tether_exit_timed(&d, &["exec", "somecmd", "--timeout-ms", "8000"]);
    assert_eq!(
        code, 8,
        "unparsable status should exit 8 (unknown), not 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("tether-exec-output"),
        "output must still be captured for an unknown status:\n{stdout}"
    );
    assert!(
        stderr.contains("EXEC_NONPOSIX_SHELLS.md"),
        "stderr should point at the non-POSIX guide, got:\n{stderr}"
    );
    // The end marker matched immediately; we must not have waited out 8s.
    assert!(
        elapsed < Duration::from_secs(4),
        "unknown status should be reported promptly, took {elapsed:?}"
    );

    // --json exposes exit_code: null (JSON null, not the integer 0).
    let v = tether_json(&d, &["exec", "somecmd"]);
    assert!(
        v.get("exit_code").map(|c| c.is_null()).unwrap_or(false),
        "exit_code must be null for an unparsable status, got: {v}"
    );
}

#[test]
fn exec_shell_none_refuses_immediately() {
    // A device declared shell=none is a raw console: exec must refuse at once
    // with the run/send/expect hint, never hang until the timeout.
    let pty = spawn_pty();
    let d = spawn_daemon(&[format!("raw={},shell=none", pty.path)]);

    let (code, _out, stderr, elapsed) =
        tether_exit_timed(&d, &["-d", "raw", "exec", "anything", "--timeout-ms", "8000"]);
    assert_eq!(code, 1, "shell=none exec should be a usage error (1)\nstderr:\n{stderr}");
    assert!(
        stderr.contains("shell=none") && stderr.contains("run"),
        "refusal should name shell=none and point at run/send/expect, got:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "shell=none refusal must be immediate, took {elapsed:?}"
    );
}

#[test]
fn list_devices_reports_console_personality() {
    // The console personality flows daemon-side and is visible in list-devices.
    let pty = spawn_pty();
    let d = spawn_daemon(&[format!("ub={},shell=uboot,prompt==> ", pty.path)]);

    let v = tether_json(&d, &["list-devices"]);
    let dev = v
        .get("devices")
        .and_then(|a| a.as_array())
        .and_then(|a| a.first())
        .expect("one device");
    assert_eq!(dev.get("shell").and_then(|s| s.as_str()), Some("uboot"));
    assert_eq!(dev.get("prompt").and_then(|s| s.as_str()), Some("=> "));
    // shell=uboot defaults the line terminator to cr.
    assert_eq!(dev.get("newline").and_then(|s| s.as_str()), Some("cr"));
}

#[test]
fn run_defaults_until_and_newline_from_device_prompt() {
    // With a device `prompt=`, `run` needs no -u; and shell=uboot supplies the
    // cr line terminator so the command actually submits.
    let pair = spawn_pty_pair();
    spawn_fake_uboot(&pair.b);
    let d = spawn_daemon(&[format!("ub={},shell=uboot,prompt==> ", pair.a)]);

    let (code, stdout, stderr) = tether_exit(&d, &["-d", "ub", "run", "mdio"]);
    assert_eq!(
        code, 0,
        "run should default -u to the device prompt and match it\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("tether-exec-output"),
        "run should capture the command output, got:\n{stdout}"
    );
}

#[test]
fn run_without_until_or_prompt_errors() {
    // No -u and no device prompt → a helpful usage error, not a hang.
    let pty = spawn_pty();
    let d = spawn_daemon(std::slice::from_ref(&pty.path));

    let (code, _out, stderr, elapsed) =
        tether_exit_timed(&d, &["run", "something", "--timeout-ms", "8000"]);
    assert_eq!(code, 1, "missing -u with no prompt= should be a usage error\nstderr:\n{stderr}");
    assert!(
        stderr.contains("--until") || stderr.contains("-u"),
        "error should ask for -u/--until, got:\n{stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "should fail fast, took {elapsed:?}"
    );
}

#[test]
fn uboot_crlf_double_executes() {
    // Regression: CRLF toward U-Boot runs each command twice (CR runs it, the
    // trailing LF repeats it). The mock models this, so `run --newline crlf`
    // sees the *second* execution's counter.
    let pair = spawn_pty_pair();
    spawn_fake_uboot(&pair.b);
    let d = spawn_daemon(&[format!("ub={},shell=uboot", pair.a)]);

    let (code, _out, stderr) = tether_exit(&d, &[
        "-d", "ub", "run", "probe", "-u", "UEXEC2", "--newline", "crlf", "--timeout-ms", "3000",
    ]);
    assert_eq!(
        code, 0,
        "crlf must double-execute (UEXEC2 should appear)\nstderr:\n{stderr}"
    );
}

#[test]
fn uboot_cr_executes_once() {
    // The flip side: CR-only runs each command exactly once, so a second
    // execution (UEXEC2) never appears and `run` times out (124).
    let pair = spawn_pty_pair();
    spawn_fake_uboot(&pair.b);
    let d = spawn_daemon(&[format!("ub={},shell=uboot", pair.a)]);

    let (code, _out, _stderr) = tether_exit(&d, &[
        "-d", "ub", "run", "probe", "-u", "UEXEC2", "--newline", "cr", "--timeout-ms", "1500",
    ]);
    assert_eq!(code, 124, "cr must execute exactly once (no UEXEC2 → timeout)");
}

// ---------- raw tty helpers (for the PTY-bridge test) ----------

fn open_raw_tty(path: &str) -> i32 {
    use std::ffi::CString;
    let c = CString::new(path).unwrap();
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK) };
    assert!(fd >= 0, "open {path}: {}", std::io::Error::last_os_error());
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) == 0 {
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(fd, libc::TCSANOW, &mut t);
        }
    }
    fd
}

fn write_tty(fd: i32, mut data: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !data.is_empty() && Instant::now() < deadline {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const _, data.len()) };
        if n > 0 {
            data = &data[n as usize..];
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Read from `fd` until `needle` appears or `timeout` elapses.
fn tty_sees(fd: i32, needle: &[u8], timeout: Duration) -> bool {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
        if n > 0 {
            buf.extend_from_slice(&tmp[..n as usize]);
            if buf.windows(needle.len()).any(|w| w == needle) {
                return true;
            }
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    false
}

#[test]
fn pty_bridge_shares_port_both_directions() {
    // A non-tether tool opens the daemon's virtual port (`pty=<link>`) and
    // exchanges bytes with the device in both directions, while the real
    // device end is held by the test (a socat-backed fake board).
    let pair = spawn_pty_pair();
    let link = format!("/tmp/tether-it-pty-{}-{}.pty", std::process::id(), unique_id());
    let d = spawn_daemon(&[format!("dev={},pty={}", pair.a, link)]);

    // Wait for the daemon to publish the symlink.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !Path::new(&link).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(Path::new(&link).exists(), "daemon should publish the pty symlink");

    let tool = open_raw_tty(&link); // external serial tool on the virtual port
    let board = open_raw_tty(&pair.b); // far end of the fake device
    std::thread::sleep(Duration::from_millis(250));

    // tool → device
    write_tty(tool, b"PING-tool\n");
    assert!(
        tty_sees(board, b"PING-tool", Duration::from_secs(3)),
        "bytes written to the virtual port should reach the device"
    );

    // device → tool
    write_tty(board, b"PONG-dev\n");
    assert!(
        tty_sees(tool, b"PONG-dev", Duration::from_secs(3)),
        "device output should reach the virtual port"
    );

    unsafe {
        libc::close(tool);
        libc::close(board);
    }
    let _ = std::fs::remove_file(&link);
    drop(d);
}

#[test]
fn client_pty_bridges_and_cleans_up_on_sigterm() {
    // `tether pty --link <path>` (the on-demand client-side virtual port):
    // prints the path on stdout once ready, bridges bytes both directions,
    // and removes the symlink + pid sidecar when terminated.
    use std::io::Read as _;

    let pair = spawn_pty_pair();
    let d = spawn_daemon(&[format!("dev={}", pair.a)]);
    let link = format!(
        "/tmp/tether-it-cpty-{}-{}.pty",
        std::process::id(),
        unique_id()
    );

    let mut client = Command::new(TETHER)
        .args(["-s", &d.socket, "-d", "dev", "pty", "--link", &link])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tether pty");

    // Readiness contract: the link path arrives on stdout (one line, flushed)
    // only after the pty exists, the link is claimed, and the session is
    // attached — so reading it is the CI-safe "port is usable" signal.
    let mut stdout = client.stdout.take().expect("piped stdout");
    let path_line = {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while let Ok(1) = stdout.read(&mut byte) {
                if byte[0] == b'\n' {
                    break;
                }
                buf.push(byte[0]);
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("tether pty should print the link path within 5s")
    };
    assert_eq!(path_line, link, "stdout should carry exactly the link path");
    assert!(Path::new(&link).exists(), "link should exist at readiness");

    let tool = open_raw_tty(&link); // external serial tool on the virtual port
    let board = open_raw_tty(&pair.b); // far end of the fake device
    std::thread::sleep(Duration::from_millis(250));

    write_tty(tool, b"PING-client-pty\n");
    assert!(
        tty_sees(board, b"PING-client-pty", Duration::from_secs(3)),
        "tool bytes should reach the device through the client bridge"
    );
    write_tty(board, b"PONG-to-client\n");
    assert!(
        tty_sees(tool, b"PONG-to-client", Duration::from_secs(3)),
        "device bytes should reach the tool through the client bridge"
    );

    unsafe {
        libc::close(tool);
        libc::close(board);
    }

    // SIGTERM must remove the link and its pid sidecar (PtyLinkGuard).
    unsafe { libc::kill(client.id() as i32, libc::SIGTERM) };
    let _ = client.wait();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Path::new(&link).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!Path::new(&link).exists(), "SIGTERM should remove the link");
    assert!(
        !Path::new(&format!("{link}.pid")).exists(),
        "SIGTERM should remove the pid sidecar"
    );
    drop(d);
}

#[test]
fn client_pty_lock_blocks_other_writers() {
    // `tether pty --lock` holds the exclusive writer lock: another client's
    // `send` fails with lock contention (exit 6) while the pty runs, and
    // succeeds again once it exits (teardown releases the lock).
    let pair = spawn_pty_pair();
    let d = spawn_daemon(&[format!("dev={}", pair.a)]);
    let link = format!(
        "/tmp/tether-it-lpty-{}-{}.pty",
        std::process::id(),
        unique_id()
    );

    let mut client = Command::new(TETHER)
        .args(["-s", &d.socket, "-d", "dev", "pty", "--link", &link, "--lock"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tether pty --lock");

    // Wait for readiness via the link appearing, then a beat for the lock RPC.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !Path::new(&link).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(600));

    let (code, _out, err) = tether_exit(&d, &["-d", "dev", "send", "intrude", "--newline", "lf"]);
    assert_eq!(
        code, 6,
        "send should fail with lock contention (exit 6) while --lock holds; stderr:\n{err}"
    );

    unsafe { libc::kill(client.id() as i32, libc::SIGTERM) };
    let _ = client.wait();
    std::thread::sleep(Duration::from_millis(400));

    let (code2, _out2, err2) = tether_exit(&d, &["-d", "dev", "send", "ok-now", "--newline", "lf"]);
    assert_eq!(
        code2, 0,
        "send should succeed once the locking pty exits; stderr:\n{err2}"
    );
    let _ = std::fs::remove_file(&link);
    drop(d);
}

#[test]
fn ports_handler_returns_array() {
    // `tether ports` calls the daemon's list_ports RPC. Smoke-check it
    // returns an array (may be empty in restricted environments — both
    // are fine, we just want the shape to be stable).
    let pty = spawn_pty();
    let d = spawn_daemon(&[pty.path.clone()]);
    let v = tether_json(&d, &["ports"]);
    assert!(v.get("ports").and_then(|p| p.as_array()).is_some());
}

#[test]
fn survives_accept_error_under_fd_exhaustion() {
    // Regression test for a silent-crash bug: the UDS/TCP accept loops used
    // to treat *any* accept() error as fatal and `break`, which unwound
    // `main()` and exited the whole daemon cleanly (no panic, no signal —
    // just gone, socket file left behind) while every other live session
    // was torn down with it. accept() can fail transiently under fd
    // pressure (EMFILE/ENFILE) or from an aborted peer (ECONNABORTED)
    // without the listener itself being broken.
    //
    // Here we lower the daemon's RLIMIT_NOFILE so a burst of connections
    // reliably drives `accept()` into EMFILE, then confirm the daemon is
    // still alive and answering RPCs afterward instead of having quietly
    // exited.
    use std::os::unix::net::UnixStream;

    let pty = spawn_pty();
    let d = spawn_daemon_with_fd_limit(std::slice::from_ref(&pty.path), 48);

    // Open far more concurrent connections than the fd budget allows. Most
    // of these will themselves fail to connect (that's fine and expected —
    // we're pressuring the daemon's fd table, not asserting on the client
    // side) — what matters is what happens to the daemon.
    let mut conns: Vec<UnixStream> = Vec::new();
    for _ in 0..200 {
        if let Ok(s) = UnixStream::connect(&d.socket) {
            conns.push(s);
        }
    }
    // Give the daemon a moment to run its accept loop against the flood.
    std::thread::sleep(Duration::from_millis(300));
    drop(conns);

    // The old code would have exited main() right here — before or during
    // the flood — leaving the socket file behind but nothing listening on
    // it. Confirm the daemon is still up and serving by round-tripping a
    // real RPC.
    //
    // Retry for a while: the daemon may still be working through the queued
    // flood, short of fds. macOS then drops the connection accept() failed on
    // (Linux leaves it queued), and that can be ours. A daemon that is gone
    // never answers, so this still catches the crash.
    let deadline = Instant::now() + Duration::from_secs(5);
    while tether_exit(&d, &["status"]).0 != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let v = tether_json(&d, &["status"]);
    assert_eq!(
        v.get("device").and_then(|dv| dv.get("path")).and_then(|s| s.as_str()),
        Some(pty.path.as_str()),
        "daemon should still be alive and answering `status` after an fd-exhaustion accept() error, got: {v}"
    );
}

#[test]
fn zz_probe_flood() {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    for _ in 0..12 {
        let stop = stop.clone();
        std::thread::spawn(move || while !stop.load(Ordering::Relaxed) { std::hint::spin_loop() });
    }
    for wait in [300u64, 50, 0] {
        let (mut first, mut recovered, mut ms, mut why) = (0, 0, 0, String::new());
        let n = 30;
        for _ in 0..n {
            let pty = spawn_pty();
            let d = spawn_daemon_with_fd_limit(std::slice::from_ref(&pty.path), 48);
            let conns: Vec<_> = (0..200).filter_map(|_| UnixStream::connect(&d.socket).ok()).collect();
            std::thread::sleep(Duration::from_millis(wait));
            drop(conns);
            let (code, _, err) = tether_exit(&d, &["status"]);
            if code != 0 {
                first += 1;
                why = err;
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(100));
                    if tether_exit(&d, &["status"]).0 == 0 {
                        recovered += 1;
                        ms = ms.max(t.elapsed().as_millis());
                        break;
                    }
                }
            }
        }
        let _ = writeln!(std::io::stderr(), "PROBE wait={wait}ms: {n} runs, first try failed {first}, recovered {recovered}, slowest {ms} ms, {why:?}");
    }
    stop.store(true, Ordering::Relaxed);
}
