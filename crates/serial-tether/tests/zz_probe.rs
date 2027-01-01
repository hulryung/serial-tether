//! TEMPORARY: removed before merge.
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};

#[test]
fn accept_emfile_drops_connection() {
    let path = format!("/tmp/zzprobe-{}.sock", std::process::id());
    let _ = std::fs::remove_file(&path);
    let l = UnixListener::bind(&path).unwrap();
    l.set_nonblocking(true).unwrap();
    let mut c = UnixStream::connect(&path).unwrap();
    c.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
    let lim = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) }, 0);
    let mut hog = Vec::new();
    while let Ok(f) = std::fs::File::open("/dev/null") { hog.push(f); }
    let first = l.accept().map(|_| ());
    hog.clear();
    let second = l.accept().map(|_| ());
    let mut b = [0u8; 1];
    let _ = writeln!(std::io::stderr(), "PROBE accept: full={first:?} after-free={second:?} client-read={:?}", c.read(&mut b));
    let _ = std::fs::remove_file(&path);
}
