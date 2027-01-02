//! `tether start` / `tether stop` and the config file.

use std::fs;
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const TETHER: &str = env!("CARGO_BIN_EXE_tether");
static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A PTY. Both ends stay open, so that the daemon may come and go.
struct Board {
    path: String,
    _ends: [OwnedFd; 2],
}

fn board() -> Board {
    let (mut m, mut s) = (-1, -1);
    let mut name = [0 as libc::c_char; 256];
    // SAFETY: the out-params are valid, and each fd gets one owner.
    unsafe {
        assert_eq!(libc::openpty(&mut m, &mut s, null_mut(), null_mut(), null_mut()), 0);
        assert_eq!(libc::ttyname_r(s, name.as_mut_ptr(), name.len()), 0);
        let path = std::ffi::CStr::from_ptr(name.as_ptr()).to_str().unwrap().to_string();
        Board { path, _ends: [OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)] }
    }
}

/// A home directory and a socket of its own. Dropping it stops the daemon.
struct Home {
    dir: PathBuf,
    socket: String,
}

impl Home {
    fn new() -> Self {
        let id = format!("{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(format!("tether-home-{id}"));
        fs::create_dir_all(&dir).unwrap();
        // Named so that other tether commands find it, as they would the real one.
        Self { dir, socket: format!("/tmp/tetherd-bg-it-{id}.sock") }
    }

    fn tether(&self, args: &[&str]) -> Output {
        let mut c = Command::new(TETHER);
        for var in ["TETHER_CONFIG", "TETHER_SOCKET", "TETHER_DEVICE", "XDG_CONFIG_HOME", "XDG_STATE_HOME"] {
            c.env_remove(var);
        }
        c.env("HOME", &self.dir).args(["-s", &self.socket]).args(args).output().unwrap()
    }

    /// Run with `--json`; it has to succeed.
    fn ok(&self, args: &[&str]) -> Value {
        let o = self.tether(&[&["--json"], args].concat());
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    }

    /// It has to fail; returns the message.
    fn fails(&self, args: &[&str]) -> String {
        let o = self.tether(args);
        assert!(!o.status.success(), "{args:?} worked: {}", String::from_utf8_lossy(&o.stdout));
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    fn config(&self) -> PathBuf {
        self.dir.join(".config/tether/config.toml")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.tether(&["stop"]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn set_up_once_then_start_and_stop() {
    let (home, b) = (Home::new(), board());
    let v = home.ok(&["start", &format!("lab={}", b.path), "-b", "9600"]);
    assert_eq!(v["started"], json!(true));
    let d = &v["devices"][0];
    assert_eq!((&d["id"], &d["baud"], &d["connected"]), (&json!("lab"), &json!(9600), &json!(true)));
    let pid = v["pid"].as_i64().unwrap() as i32;
    // SAFETY: plain FFI call. In a session of its own, no terminal takes it down.
    assert_eq!(unsafe { libc::getsid(pid) }, pid);

    // Again: nothing to do. With other settings: says so, and changes nothing.
    assert_eq!(home.ok(&["start"])["started"], json!(false));
    assert_eq!(home.ok(&["start", &format!("lab={}", b.path), "-b", "9600"])["pid"], json!(pid));
    let saved = fs::read_to_string(home.config()).unwrap();
    assert!(home.fails(&["start", &format!("lab={}", b.path), "-b", "115200"]).contains("tether stop"));
    assert_eq!(fs::read_to_string(home.config()).unwrap(), saved);

    assert_eq!(home.ok(&["stop"])["stopped"], json!(true));
    assert!(!Path::new(&home.socket).exists());
    assert_eq!(home.ok(&["stop"])["stopped"], json!(false));

    // From now on without arguments.
    let v = home.ok(&["start"]);
    assert_eq!((&v["devices"][0]["id"], &v["devices"][0]["baud"]), (&json!("lab"), &json!(9600)));
}

#[test]
fn a_board_may_be_plugged_in_later() {
    let (home, b) = (Home::new(), board());
    let port = home.dir.join("port");
    std::os::unix::fs::symlink(&b.path, &port).unwrap();
    home.ok(&["start", &format!("lab={}", port.display())]);
    home.ok(&["stop"]);

    fs::remove_file(&port).unwrap();
    let d = home.ok(&["start"])["devices"][0].clone();
    assert_eq!(d["connected"], json!(false));
    assert!(d["connect_error"].as_str().unwrap().contains("does not exist"), "{d}");

    std::os::unix::fs::symlink(&b.path, &port).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while home.ok(&["list-devices"])["devices"][0]["connected"] != json!(true) {
        assert!(Instant::now() < deadline, "the board was not picked up");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn mistakes_leave_the_config_alone() {
    let (home, b) = (Home::new(), board());
    let e = home.fails(&["start", &format!("lab={},shell=bash", b.path)]);
    assert!(e.contains("invalid shell"), "{e}");
    assert!(home.fails(&["start", "lab=/dev/no-such-port"]).contains("does not exist"));
    assert!(!home.config().exists());

    home.ok(&["start", &format!("lab={}", b.path)]);
    home.ok(&["stop"]);
    let broken = fs::read_to_string(home.config()).unwrap().replace("baud", "bawd");
    fs::write(home.config(), &broken).unwrap();
    let e = home.fails(&["start"]);
    assert!(e.contains("bawd") && e.contains("lab"), "{e}");
    assert_eq!(fs::read_to_string(home.config()).unwrap(), broken);
}

#[test]
fn refuses_a_port_another_daemon_has() {
    let (one, two, b) = (Home::new(), Home::new(), board());
    one.ok(&["start", &format!("a={}", b.path)]);
    let e = two.fails(&["start", &format!("b={}", b.path)]);
    assert!(e.contains("already open") && e.contains(&one.socket), "{e}");
    assert!(!two.config().exists());
}
