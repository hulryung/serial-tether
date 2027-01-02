//! Daemon robustness: the auth gate, lost wake-ups, dead clients, a device
//! that stops accepting input, and buffer replay.
//!
//! The fake device is a PTY whose master end the test holds directly (no
//! socat), so a test decides exactly when the "device" reads and writes.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const TETHERD: &str = env!("CARGO_BIN_EXE_tetherd");
const TETHER: &str = env!("CARGO_BIN_EXE_tether");

const NOT_INITIALIZED: i64 = -32011;

static COUNTER: AtomicU32 = AtomicU32::new(0);

// ---------- Fake device ----------

struct FakeDevice {
    /// What the "board" reads from and writes to.
    master: File,
    path: String,
    /// Keeps the PTY alive while the daemon closes and reopens its end.
    _slave: OwnedFd,
}

impl FakeDevice {
    fn new() -> Self {
        let (mut m, mut s) = (-1, -1);
        let mut name = [0 as libc::c_char; 256];
        // SAFETY: all out-params are valid; the fds are checked before use and
        // owned by exactly one wrapper each.
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            libc::cfmakeraw(&mut tio);
            let null = std::ptr::null_mut();
            assert_eq!(libc::openpty(&mut m, &mut s, null, &mut tio, null as *mut _), 0);
            assert_eq!(libc::ttyname_r(s, name.as_mut_ptr(), name.len()), 0);
            let path = std::ffi::CStr::from_ptr(name.as_ptr()).to_str().unwrap().to_string();
            Self { master: File::from_raw_fd(m), path, _slave: OwnedFd::from_raw_fd(s) }
        }
    }

    fn emit(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("device write");
    }
}

// ---------- Daemon ----------

struct Daemon {
    child: Child,
    socket: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn spawn_daemon(dev: &FakeDevice, extra: &[&str]) -> Daemon {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let socket = format!("/tmp/tetherd-daemon-it-{}-{n}.sock", std::process::id());
    let child = Command::new(TETHERD)
        // Keep out of the developer's own logs.
        .env("TETHER_NO_LOG", if extra.contains(&"--log-dir") { "" } else { "1" })
        .args(["-s", &socket, "-D", &dev.path])
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tetherd");
    let d = Daemon { child, socket };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !Path::new(&d.socket).exists() {
        assert!(Instant::now() < deadline, "tetherd did not bind its socket");
        std::thread::sleep(Duration::from_millis(20));
    }
    // Wait for the serial task to open the port too.
    let mut c = Client::uds(&d);
    c.hello(None);
    while c.ok("status", json!({}))["device"]["connected"] != json!(true) {
        assert!(Instant::now() < deadline, "device did not open");
        std::thread::sleep(Duration::from_millis(20));
    }
    d
}

// ---------- Raw JSON-RPC client ----------

struct Client {
    w: Box<dyn Write>,
    r: BufReader<Box<dyn Read>>,
    next_id: i64,
}

impl Client {
    fn uds(d: &Daemon) -> Self {
        let s = UnixStream::connect(&d.socket).expect("connect uds");
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let r: Box<dyn Read> = Box::new(s.try_clone().unwrap());
        Self { w: Box::new(s), r: BufReader::new(r), next_id: 1 }
    }

    fn tcp(port: u16) -> Self {
        let s = TcpStream::connect(("127.0.0.1", port)).expect("connect tcp");
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let r: Box<dyn Read> = Box::new(s.try_clone().unwrap());
        Self { w: Box::new(s), r: BufReader::new(r), next_id: 1 }
    }

    fn post(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.w.write_all(format!("{req}\n").as_bytes()).expect("write request");
        id
    }

    fn wait(&mut self, id: i64) -> Value {
        loop {
            let mut line = String::new();
            let n = self.r.read_line(&mut line).expect("read response");
            assert!(n > 0, "daemon closed the connection");
            let v: Value = serde_json::from_str(&line).expect("json");
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.post(method, params);
        self.wait(id)
    }

    fn ok(&mut self, method: &str, params: Value) -> Value {
        let v = self.call(method, params);
        assert!(v.get("result").is_some(), "{method} failed: {v}");
        v["result"].clone()
    }

    fn hello(&mut self, token: Option<&str>) -> Value {
        self.call(
            "hello",
            json!({
                "protocol_version": tether_protocol::PROTOCOL_VERSION,
                "client": {"name": "daemon-test", "version": "0", "kind": "agent"},
                "auth_token": token,
            }),
        )
    }

    /// `hello` + `attach`; returns the session id.
    fn attach(&mut self, replay: &str) -> String {
        self.hello(None);
        self.ok("attach", json!({"mode": "rw", "replay": replay}))["session_id"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

fn literal(p: &str) -> Value {
    json!({"pattern": p, "regex": false})
}

// ---------- Tests ----------

#[test]
fn nothing_but_hello_works_before_authentication() {
    let dev = FakeDevice::new();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let bind = format!("127.0.0.1:{port}");
    let d = spawn_daemon(&dev, &["--tcp", &bind, "--auth-token", "secret"]);

    let methods = [
        "attach", "detach", "send", "expect", "run", "lock", "unlock", "status", "list_ports",
        "list_devices", "set_device", "reconnect", "send_break", "set_dtr", "set_rts",
        "drive_lines", "read_modem_status", "disconnect_device", "connect_device",
    ];
    let mut c = Client::tcp(port);
    for m in methods {
        let r = c.call(m, json!({"baud": 9600}));
        assert_eq!(r["error"]["code"], json!(NOT_INITIALIZED), "{m} before hello: {r}");
    }
    // A rejected hello must not open the gate either.
    assert!(c.hello(Some("wrong")).get("error").is_some());
    let r = c.call("disconnect_device", json!({}));
    assert_eq!(r["error"]["code"], json!(NOT_INITIALIZED), "after bad token: {r}");

    // The device was left alone, and the right token still works.
    assert!(c.hello(Some("secret")).get("result").is_some());
    let st = c.ok("status", json!({}));
    assert_eq!(st["device"]["connected"], json!(true));
    assert_eq!(st["device"]["baud"], json!(115200));
    drop(d);
}

/// Output landing between the daemon's buffer read and its wait used to be
/// noticed only at the timeout. Roughly 1 run in 10 hit it at this size.
#[test]
fn run_with_long_output_returns_as_soon_as_the_prompt_arrives() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &["--buffer-capacity", "1000000"]);
    let mut c = Client::uds(&d);
    let sid = c.attach("now");

    std::thread::spawn(move || {
        let chunk = b"\x1b[0mThe quick brown fox jumps over the lazy dog, again and again.\r\n".repeat(60);
        let mut buf = [0u8; 256];
        while matches!(dev.master.read(&mut buf), Ok(n) if n > 0) {
            for _ in 0..25 {
                dev.emit(&chunk);
            }
            dev.emit(b"=> ");
        }
    });

    for i in 0..60 {
        let r = c.ok(
            "run",
            json!({"session_id": sid, "data_text": "x\r", "until": literal("=> "),
                   "timeout_ms": 5000, "max_output_bytes": 100}),
        );
        let ms = r["duration_ms"].as_u64().unwrap();
        assert!(ms < 4500, "run {i} sat until the timeout ({ms}ms)");
    }
}

#[test]
fn client_dying_mid_run_releases_the_lock() {
    let dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let mut a = Client::uds(&d);
    let sa = a.attach("now");
    a.post(
        "run",
        json!({"session_id": sa, "data_text": "x", "until": literal("NEVER"), "timeout_ms": 15000}),
    );
    let mut b = Client::uds(&d);
    let sb = b.attach("now");
    while b.ok("status", json!({}))["lock"]["holder_session_id"] != json!(sa) {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(a);

    let t = Instant::now();
    b.ok("lock", json!({"session_id": sb, "preempt": "queue"}));
    assert!(t.elapsed() < Duration::from_secs(5), "waited {:?} for a dead client", t.elapsed());
}

#[test]
fn client_dying_with_an_open_expect_releases_its_exclusive_lock() {
    let dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let mut a = Client::uds(&d);
    let sa = a.attach("now");
    a.ok("lock", json!({"session_id": sa}));
    a.post("expect", json!({"session_id": sa, "pattern": "NEVER", "regex": false}));
    drop(a);

    let mut b = Client::uds(&d);
    let sb = b.attach("now");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let r = b.call("send", json!({"session_id": sb, "data_text": "x"}));
        if r.get("result").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "lock outlived its holder: {r}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Start a write far bigger than the PTY can hold and never read it.
fn stall_device(d: &Daemon) -> (Client, i64) {
    let mut a = Client::uds(d);
    let sa = a.attach("now");
    let id = a.post("send", json!({"session_id": sa, "data_text": "x".repeat(200_000)}));
    std::thread::sleep(Duration::from_millis(300));
    (a, id)
}

#[test]
fn output_and_reconnect_keep_working_while_the_device_refuses_input() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let (mut a, send_id) = stall_device(&d);

    dev.emit(b"PANIC: oops\r\n");
    let mut b = Client::uds(&d);
    let sb = b.attach("start");
    b.ok(
        "expect",
        json!({"session_id": sb, "pattern": "PANIC", "regex": false, "timeout_ms": 2000}),
    );

    let r = b.ok("reconnect", json!({"wait": true, "timeout_ms": 3000}));
    assert_eq!(r["reconnected"], json!(true), "{r}");
    let r = a.wait(send_id);
    let msg = r["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("mid-write"), "interrupted send should say so: {r}");
}

#[test]
fn stalled_write_fails_instead_of_hanging_and_the_port_recovers() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let (mut a, send_id) = stall_device(&d);

    // Steady output must not keep postponing the stall check.
    let mut device_out = dev.master.try_clone().unwrap();
    std::thread::spawn(move || {
        while device_out.write_all(b".").is_ok() {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let r = a.wait(send_id);
    let msg = r["error"]["message"].as_str().unwrap_or_default();
    assert!(msg.contains("not accepting input"), "{r}");

    // The device starts reading again: later writes go through.
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while matches!(dev.master.read(&mut buf), Ok(n) if n > 0) {}
    });
    let mut b = Client::uds(&d);
    let sb = b.attach("now");
    b.ok("send", json!({"session_id": sb, "data_text": "hello"}));
}

#[test]
fn tail_from_start_replays_the_buffer_of_a_quiet_device() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    dev.emit(b"last words\r\n");
    let mut c = Client::uds(&d);
    c.hello(None);
    while c.ok("status", json!({}))["buffer"]["head_seq"] != json!(12) {
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut tail = Command::new(TETHER)
        .args(["-s", &d.socket, "tail", "--from", "start"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn tether tail");
    let mut out = BufReader::new(tail.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = out.read_line(&mut line);
        let _ = tx.send(line);
    });
    let got = rx.recv_timeout(Duration::from_secs(5));
    let _ = tail.kill();
    let _ = tail.wait();
    assert_eq!(got.expect("tail printed nothing"), "last words\r\n");
}

/// RTS belongs to the driver under hardware flow control, so a reset through it
/// must fail loudly rather than appear to work.
#[test]
fn rts_cannot_be_driven_under_hardware_flow_control() {
    let dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &["--flow-control", "hardware"]);
    let mut c = Client::uds(&d);
    c.hello(None);
    for (method, params) in [
        ("set_rts", json!({"on": true})),
        ("drive_lines", json!({"steps": [{"rts": true, "wait_ms": 1}, {"rts": false}]})),
    ] {
        let r = c.call(method, params);
        // macOS PTYs end up on the backend without any modem lines.
        let want = if cfg!(target_os = "linux") { -32008 } else { -32007 };
        assert_eq!(r["error"]["code"], json!(want), "{method}: {r}");
    }
}

#[test]
fn drive_lines_rejects_empty_and_endless_sequences() {
    let dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let mut c = Client::uds(&d);
    c.hello(None);
    for steps in [json!([]), json!([{"wait_ms": 60_000}, {"wait_ms": 1}]), json!([{"wait_ms": u64::MAX}, {"wait_ms": 1}])] {
        let r = c.call("drive_lines", json!({"steps": steps}));
        assert_eq!(r["error"]["code"], json!(-32602), "{r}");
    }
}

/// The boot log must come through while a reset sequence is still waiting.
/// (Linux only: needs a PTY on the tty backend. Waits alone touch no line.)
#[cfg(target_os = "linux")]
#[test]
fn output_is_read_while_a_line_sequence_waits() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let mut c = Client::uds(&d);
    c.hello(None);
    let t0 = Instant::now();
    let id = c.post("drive_lines", json!({"steps": [{"wait_ms": 1500}]}));
    std::thread::sleep(Duration::from_millis(200));
    dev.emit(b"rst:0x1 (POWERON_RESET)");

    let mut other = Client::uds(&d);
    other.hello(None);
    while other.ok("status", json!({}))["buffer"]["head_seq"] != json!(23) {
        assert!(t0.elapsed() < Duration::from_millis(1400), "output held up by the sequence");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(c.wait(id).get("result").is_some());
    assert!(t0.elapsed() >= Duration::from_millis(1500));
}

#[test]
fn expect_positions_count_stripped_escapes() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    dev.emit(b"\x1b[31mred\x1b[0m $ ");
    let mut c = Client::uds(&d);
    let sid = c.attach("start");
    let p = json!({"session_id": sid, "pattern": "$ ", "regex": false, "strip_ansi": true, "timeout_ms": 300});
    let m = c.ok("expect", p.clone());
    assert_eq!((&m["match_seq"], &m["end_seq"]), (&json!(13), &json!(15)));
    // The cursor is past the prompt, so it isn't found a second time.
    assert_eq!(c.call("expect", p)["error"]["code"], json!(-32001));
}

// ---------- Log file ----------

fn log_dir() -> String {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}/tether-log-it-{}-{n}", std::env::temp_dir().display(), std::process::id())
}

/// Run `tether` as `kim`; `dir` is where it looks if no daemon answers.
fn tether(socket: &str, dir: &str, args: &[&str]) -> (String, String) {
    let out = Command::new(TETHER)
        .args(["-s", socket])
        .args(args)
        .envs([("TETHER_USER", "kim"), ("TETHER_LOG_DIR", dir)])
        .output()
        .expect("run tether");
    (String::from_utf8_lossy(&out.stdout).into(), String::from_utf8_lossy(&out.stderr).into())
}

/// The night's crash is still there in the morning: after more output than the
/// buffer holds, and after the daemon was killed.
#[test]
fn the_log_file_outlives_the_buffer_and_the_daemon() {
    let mut dev = FakeDevice::new();
    let dir = log_dir();
    let d = spawn_daemon(&dev, &["--log-dir", &dir, "--buffer-capacity", "1024"]);
    dev.emit(b"Kernel panic - not syncing\r\n");
    for i in 0..100 {
        dev.emit(format!("rebooting, line {i:04}\r\n").as_bytes());
    }
    tether(&d.socket, &dir, &["send", "dmesg", "--newline", "cr"]);
    dev.emit(b"login: ");

    let deadline = Instant::now() + Duration::from_secs(5);
    let all = loop {
        let (text, err) = tether(&d.socket, &dir, &["log", "--since", "1h"]);
        if text.ends_with("< login:\n") {
            break text;
        }
        assert!(Instant::now() < deadline, "{text}\n{err}");
        std::thread::sleep(Duration::from_millis(100));
    };
    for want in [" * tetherd ", " * connected: ", " < Kernel panic - not syncing\n", "line 0099\n", " > [tether send kim] dmesg\n"] {
        assert!(all.contains(want), "{want:?} is missing:\n{all}");
    }
    let (buffered, _) = tether(&d.socket, &dir, &["log", "-n", "1000"]);
    assert!(!buffered.contains("panic"), "the buffer was meant to be too small");

    let (json, _) = tether(&d.socket, &dir, &["--json", "log", "--grep", "dmesg"]);
    let v: Value = serde_json::from_str(&json).expect(&json);
    let e = &v["entries"][0];
    assert_eq!((&e["kind"], &e["from"], &e["text"]), (&json!("input"), &json!("tether send kim"), &json!("dmesg")));
    assert_eq!(v["truncated"], json!(false));

    let socket = d.socket.clone();
    drop(d); // SIGKILL
    let (text, err) = tether(&socket, &dir, &["log", "--grep", "panic"]);
    assert!(text.contains("Kernel panic") && text.lines().count() == 1, "{text}\n{err}");
    assert!(err.contains("no daemon is running"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn no_log_means_no_files() {
    let dev = FakeDevice::new();
    let dir = log_dir();
    let d = spawn_daemon(&dev, &["--log-dir", &dir, "--no-log"]);
    let (_, err) = tether(&d.socket, &dir, &["log", "--history"]);
    assert!(err.contains("keeps no log file"), "{err}");
    assert!(!Path::new(&dir).exists());
}
