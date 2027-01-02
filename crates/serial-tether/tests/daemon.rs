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
use std::sync::{Arc, Mutex};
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

// ---------- Half-typed lines ----------

/// A console that echoes keys and knows `exec`'s markers. Returns every line it
/// was made to run.
fn spawn_console(dev: &mut FakeDevice) -> Arc<Mutex<Vec<String>>> {
    dev.emit(b"\r\nboard# ");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let (log, mut tty) = (lines.clone(), dev.master.try_clone().unwrap());
    std::thread::spawn(move || {
        let mut line = String::new();
        let mut key = [0u8; 1];
        while tty.read_exact(&mut key).is_ok() {
            if key[0] == 0x03 {
                line.clear();
                let _ = tty.write_all(b"^C\r\nboard# ");
                continue;
            }
            if key[0] != b'\r' {
                line.push(key[0] as char);
                let _ = tty.write_all(&key);
                continue;
            }
            let mut out = String::from("\r\n");
            for part in line.split("; ").filter_map(|c| c.strip_prefix("echo ")) {
                out += &part.replace('"', "").replace("$?", "0");
                out += "\r\n";
            }
            log.lock().unwrap().push(std::mem::take(&mut line));
            let _ = tty.write_all((out + "board# ").as_bytes());
        }
    });
    lines
}

fn tether(d: &Daemon, args: &[&str]) -> (i32, String) {
    let out = Command::new(TETHER).args(["-s", &d.socket]).args(args).output().unwrap();
    (out.status.code().unwrap(), String::from_utf8(out.stdout).unwrap())
}

/// Type `keys` and wait for the console to echo them.
fn type_keys(c: &mut Client, sid: &str, keys: &str) {
    let sent = c.ok("send", json!({"session_id": sid, "data_text": keys, "typed": true}));
    c.ok(
        "expect",
        json!({"session_id": sid, "pattern": keys, "regex": false, "timeout_ms": 3000,
               "from_seq": sent["sent_at_seq"]}),
    );
}

#[test]
fn commands_do_not_run_what_someone_is_typing() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let ran = spawn_console(&mut dev);
    let mut person = Client::uds(&d);
    let sid = person.attach("now");
    // `run` without `-u` relies on the daemon having seen the prompt.
    person.ok("expect", json!({"session_id": sid, "pattern": "board# ", "from_seq": 0}));
    person.ok("status", json!({}));
    type_keys(&mut person, &sid, "rm -rf /data/");

    for args in [
        &["--json", "exec", "--preempt", "fail", "echo hi"][..],
        &["--json", "run", "--preempt", "fail", "echo hi"],
        &["--json", "send", "--newline", "cr", "echo hi"],
        &["--json", "sync"],
    ] {
        let (code, out) = tether(&d, args);
        assert_eq!(code, 9, "{args:?}: {out}");
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["error"], json!("line_in_use"));
    }
    assert!(ran.lock().unwrap().is_empty(), "{ran:?}");

    // Once it is erased the console is free, without an Enter.
    person.ok("send", json!({"session_id": sid, "data_text": "\x15", "typed": true}));
    assert_eq!(tether(&d, &["exec", "--preempt", "fail", "echo hi"]).0, 0);

    // On request, the old behaviour.
    type_keys(&mut person, &sid, "uptime");
    assert_eq!(tether(&d, &["send", "--force", "--newline", "cr", "!"]).0, 0);
    let sent = json!({"session_id": sid, "pattern": "uptime!\r\nboard# ", "regex": false, "from_seq": 0});
    person.ok("expect", sent);
    assert_eq!(ran.lock().unwrap().last().unwrap(), "uptime!");
}

#[test]
fn exec_waits_for_the_line_and_says_so() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let ran = spawn_console(&mut dev);
    let mut shell = Command::new(TETHER)
        .args(["-s", &d.socket, "shell"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut keys = shell.stdin.take().unwrap();
    let mut notes = BufReader::new(shell.stderr.take().unwrap()).lines();
    keys.write_all(b"echo mine").unwrap();
    let mut c = Client::uds(&d);
    let sid = c.attach("start");
    c.ok("expect", json!({"session_id": sid, "pattern": "echo mine", "from_seq": 0}));

    let exec = Command::new(TETHER)
        .args(["-s", &d.socket, "exec", "echo theirs"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let note = notes.by_ref().map(|l| l.unwrap()).find(|l| !l.trim().is_empty()).unwrap();
    assert!(note.contains("tether exec is waiting"), "{note}");
    assert!(ran.lock().unwrap().is_empty());
    keys.write_all(b"\r").unwrap();

    let out = exec.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "theirs");
    let ran = ran.lock().unwrap();
    assert_eq!(ran[0], "echo mine");
    assert!(ran[1].contains("echo theirs") && !ran[1].contains("mine"), "{ran:?}");
    drop(keys);
    let _ = shell.wait();
}

#[test]
fn giving_up_on_a_half_typed_line_releases_the_lock() {
    let mut dev = FakeDevice::new();
    let d = spawn_daemon(&dev, &[]);
    let ran = spawn_console(&mut dev);
    let (mut person, mut agent) = (Client::uds(&d), Client::uds(&d));
    let (sid, aid) = (person.attach("now"), agent.attach("now"));
    type_keys(&mut person, &sid, "ls");
    let run = json!({
        "session_id": aid, "data_text": "id\r", "until": literal("board# "),
        "timeout_ms": 3000, "typing_wait_ms": 300,
    });
    assert_eq!(agent.call("run", run.clone())["error"]["code"], json!(-32016));
    person.ok("lock", json!({"session_id": sid, "preempt": "fail"}));
    person.ok("unlock", json!({"session_id": sid}));

    // Ctrl-C, answered with a new prompt, frees the line.
    person.ok("send", json!({"session_id": sid, "data_text": "\x03", "typed": true}));
    agent.ok("run", run);
    assert_eq!(ran.lock().unwrap().len(), 1);
}
