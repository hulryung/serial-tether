//! Writes everything that happens on a device to a log file.
//!
//! The serial task hands over bytes with the time they arrived; a thread per
//! device turns them into the lines described in `history.rs`. Nothing here may
//! hold up or end the daemon: if the disk is slow or full, records are dropped
//! and the log says how many.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use regex::Regex;

use crate::handlers::strip_ansi_bytes;
use crate::history::{self, format_record, EVENT, INPUT, OUTPUT};

/// A line this long is written in pieces.
const MAX_LINE: usize = 4096;
/// An unfinished line (a prompt, the last words before a hang) is written once
/// the device has been quiet this long.
const IDLE: Duration = Duration::from_secs(1);
/// Someone stopped in the middle of typing a line.
const IDLE_INPUT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(5);

enum Msg {
    Output(Vec<u8>),
    Input(String, Vec<u8>),
    Event(String),
    Stop(SyncSender<()>),
}

struct Shared {
    tx: SyncSender<(DateTime<Local>, Msg)>,
    dir: PathBuf,
    dropped: AtomicU64,
}

/// One device's log. Cheap to clone; does nothing if logging is off.
#[derive(Clone, Default)]
pub struct DeviceLog(Option<Arc<Shared>>);

impl DeviceLog {
    pub fn start(base: &Path, device_id: &str, max_bytes: u64) -> std::io::Result<Self> {
        let dir = history::device_dir(base, device_id);
        let mut files = Files::new(dir.clone(), max_bytes);
        files.open()?;
        let (tx, rx) = sync_channel(4096);
        let shared = Arc::new(Shared { tx, dir, dropped: AtomicU64::new(0) });
        let weak = Arc::downgrade(&shared);
        std::thread::Builder::new().name(format!("log-{device_id}")).spawn(move || {
            let dropped = || weak.upgrade().map_or(0, |s| s.dropped.swap(0, Ordering::Relaxed));
            write_loop(rx, files, dropped);
        })?;
        Ok(Self(Some(shared)))
    }

    pub fn dir(&self) -> Option<&Path> {
        self.0.as_ref().map(|s| s.dir.as_path())
    }

    fn send(&self, msg: impl FnOnce() -> Msg) {
        if let Some(s) = &self.0 {
            if s.tx.try_send((Local::now(), msg())).is_err() {
                s.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn output(&self, bytes: &[u8]) {
        self.send(|| Msg::Output(bytes.to_vec()));
    }

    pub fn input(&self, sender: &str, bytes: &[u8]) {
        self.send(|| Msg::Input(sender.to_string(), bytes.to_vec()));
    }

    pub fn event(&self, text: impl Into<String>) {
        self.send(|| Msg::Event(text.into()));
    }

    /// Write out what is pending. Blocks, but not for long.
    pub fn stop(&self) {
        let Some(s) = &self.0 else { return };
        let (tx, rx) = sync_channel(1);
        if s.tx.try_send((Local::now(), Msg::Stop(tx))).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

fn write_loop(rx: Receiver<(DateTime<Local>, Msg)>, mut files: Files, dropped: impl Fn() -> u64) {
    let mut rec = Recorder::default();
    loop {
        let (at, msg) = match rx.recv_timeout(IDLE) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => {
                rec.idle(Local::now());
                files.write(&mut rec.lines);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let n = dropped();
        if n > 0 {
            rec.event(at, &format!("{n} pieces of input or output are missing here: the disk was too slow"));
        }
        let mut done = None;
        match msg {
            Msg::Output(b) => rec.output(at, &b),
            Msg::Input(sender, b) => rec.input(at, &sender, &b),
            Msg::Event(text) => rec.event(at, &text),
            Msg::Stop(tx) => {
                rec.flush();
                done = Some(tx);
            }
        }
        files.write(&mut rec.lines);
        if let Some(tx) = done {
            let _ = tx.send(());
        }
    }
}

// ---------- From bytes to lines ----------

struct Typed {
    sender: String,
    at: DateTime<Local>,
    bytes: Vec<u8>,
    /// Typed at a password prompt.
    hidden: bool,
    /// Not text: count it instead of writing it out.
    binary: bool,
}

#[derive(Default)]
struct Recorder {
    /// Finished records, for `Files::write`.
    lines: Vec<String>,
    /// The device's current line, as far as it isn't written yet.
    line: Vec<u8>,
    line_at: DateTime<Local>,
    last_output: DateTime<Local>,
    /// The part of the current line that is written already.
    shown: Vec<u8>,
    /// The line just ended with CR; a LF belongs to it.
    after_cr: bool,
    typed: Option<Typed>,
    typed_cr: bool,
}

impl Recorder {
    fn output(&mut self, at: DateTime<Local>, bytes: &[u8]) {
        self.last_output = at;
        for &b in bytes {
            if b == b'\n' {
                if !std::mem::take(&mut self.after_cr) {
                    self.end_line(at);
                }
            } else if b == b'\r' {
                // Alone, it starts a progress bar over. At the start of a line
                // it means nothing.
                if !self.line.is_empty() || !self.shown.is_empty() {
                    self.end_line(at);
                    self.after_cr = true;
                }
            } else {
                self.after_cr = false;
                if self.line.len() >= MAX_LINE && b & 0xc0 != 0x80 {
                    self.flush_line();
                }
                if self.line.is_empty() {
                    self.line_at = at;
                }
                self.line.push(b);
            }
        }
    }

    fn end_line(&mut self, at: DateTime<Local>) {
        if self.line.is_empty() && self.shown.is_empty() {
            self.lines.push(format_record(at, OUTPUT, ""));
        }
        self.flush_line();
        self.shown.clear();
    }

    /// Write the current line as far as it has come.
    fn flush_line(&mut self) {
        let raw = std::mem::take(&mut self.line);
        let text = printable(&strip_ansi_bytes(&raw), true);
        if !text.is_empty() {
            self.lines.push(format_record(self.line_at, OUTPUT, &text));
        }
        self.shown.extend_from_slice(&raw);
        let excess = self.shown.len().saturating_sub(256);
        self.shown.drain(..excess);
    }

    fn at_password_prompt(&self) -> bool {
        static PROMPT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)(pass(word|phrase|code|wd)|\bpin\b|secret|암호|비밀번호)[^:]*:\s*$").unwrap()
        });
        let line = [self.shown.as_slice(), &self.line].concat();
        PROMPT.is_match(&String::from_utf8_lossy(&strip_ansi_bytes(&line)))
    }

    fn input(&mut self, at: DateTime<Local>, sender: &str, bytes: &[u8]) {
        let binary = is_binary(bytes);
        if self.typed.as_ref().is_some_and(|t| t.sender != sender || t.binary != binary) {
            self.flush_typed();
        }
        for &b in bytes {
            if b == b'\n' && std::mem::take(&mut self.typed_cr) && self.typed.is_none() {
                continue;
            }
            let t = match &mut self.typed {
                Some(t) => t,
                None => {
                    let hidden = self.at_password_prompt();
                    self.typed.insert(Typed { sender: sender.into(), at, bytes: vec![], hidden, binary })
                }
            };
            t.at = at;
            t.bytes.push(b);
            if binary {
                continue;
            }
            self.typed_cr = b == b'\r';
            // Ctrl-C, Ctrl-D and Ctrl-Z act at once, like Enter.
            if matches!(b, b'\r' | b'\n' | 0x03 | 0x04 | 0x1a) || t.bytes.len() >= MAX_LINE {
                self.flush_typed();
            }
        }
    }

    fn flush_typed(&mut self) {
        let Some(t) = self.typed.take() else { return };
        // What the device printed before this goes first.
        self.flush_line();
        let body = t.bytes.trim_ascii_end();
        let text = if t.binary {
            format!("({} bytes of binary data)", t.bytes.len())
        } else if body.is_empty() {
            match t.bytes.last() {
                Some(b'\r' | b'\n') => "(Enter)".into(),
                _ => "(space)".into(),
            }
        } else if t.hidden {
            "(hidden: typed at a password prompt)".into()
        } else {
            unwrap_exec(&printable(body, false))
        };
        self.lines.push(format_record(t.at, INPUT, &format!("[{}] {text}", t.sender)));
    }

    fn event(&mut self, at: DateTime<Local>, text: &str) {
        self.flush();
        self.lines.push(format_record(at, EVENT, &printable(text.as_bytes(), false)));
    }

    fn flush(&mut self) {
        self.flush_typed();
        self.flush_line();
    }

    /// Nothing has happened for a while.
    fn idle(&mut self, now: DateTime<Local>) {
        let quiet = |since: DateTime<Local>, d: Duration| (now - since).to_std().is_ok_and(|q| q >= d);
        match &self.typed {
            Some(t) if !quiet(t.at, if t.binary { IDLE } else { IDLE_INPUT }) => {}
            Some(_) => self.flush(),
            // While someone types, the echo arrives a key at a time; it is
            // written as one line when they press Enter.
            None if quiet(self.last_output, IDLE) => self.flush_line(),
            None => {}
        }
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    let control = bytes.iter().filter(|b| b.is_ascii_control() && !b"\r\n\t\x1b\x08\x7f".contains(b)).count();
    // `error_len() == None` is a character cut off at the end.
    let broken = std::str::from_utf8(bytes).is_err_and(|e| e.error_len().is_some());
    bytes.len() >= 16 && (broken || control * 5 > bytes.len())
}

/// `\xNN` for anything that would garble a terminal or isn't text.
fn printable(bytes: &[u8], keep_tabs: bool) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\t' if keep_tabs => s.push(c),
                '\t' => s.push_str("\\t"),
                c if c.is_control() => {
                    let _ = write!(s, "\\x{:02x}", c as u32);
                }
                c => s.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(s, "\\x{b:02x}");
        }
    }
    s
}

/// The command inside the markers `tether exec` puts around it.
fn unwrap_exec(line: &str) -> String {
    static WRAPPED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"^echo "TETHEREXECBE""G[0-9a-f]+"; (.*); echo "TETHEREXECEN""D[0-9a-f]+=\$\?"$"#).unwrap()
    });
    WRAPPED.captures(line).map_or_else(|| line.to_string(), |c| c[1].to_string())
}

// ---------- Files ----------

/// The current log file, its successors, and the oldest ones' removal.
struct Files {
    dir: PathBuf,
    max_total: u64,
    current: Option<(File, PathBuf, u64)>,
    /// Lines that couldn't be written since this time.
    failing: Option<(Instant, u64)>,
}

impl Files {
    fn new(dir: PathBuf, max_total: u64) -> Self {
        Self { dir, max_total, current: None, failing: None }
    }

    fn max_file(&self) -> u64 {
        self.max_total / 10
    }

    fn write(&mut self, lines: &mut Vec<String>) {
        if lines.is_empty() {
            return;
        }
        let n = lines.len() as u64;
        let mut text = lines.concat();
        lines.clear();
        if let Some((at, lost)) = &mut self.failing {
            if at.elapsed() < RETRY {
                *lost += n;
                return;
            }
            let note = format!("{lost} lines are missing here: the log could not be written");
            text.insert_str(0, &format_record(Local::now(), EVENT, &note));
        }
        match self.try_write(text.as_bytes()) {
            Ok(()) => self.failing = None,
            Err(e) => {
                if self.failing.is_none() {
                    tracing::warn!(dir = %self.dir.display(), error = %e, "can't write the log; will keep trying");
                }
                self.current = None;
                self.failing = Some((Instant::now(), self.failing.map_or(0, |(_, lost)| lost) + n));
            }
        }
    }

    fn try_write(&mut self, text: &[u8]) -> std::io::Result<()> {
        // Someone may have deleted the file to start afresh.
        if self.current.as_ref().is_none_or(|(_, path, size)| *size >= self.max_file() || !path.exists()) {
            self.open()?;
        }
        let (file, _, size) = self.current.as_mut().expect("just opened");
        file.write_all(text)?;
        *size += text.len() as u64;
        Ok(())
    }

    /// Continue the newest file if it has room and no other daemon is using it;
    /// else begin a new one.
    fn open(&mut self) -> std::io::Result<()> {
        self.current = None;
        // The console may show secrets: keep it to this user.
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
        let open = |path: &Path| OpenOptions::new().create(true).append(true).mode(0o600).open(path);
        // SAFETY: the fd is open. The lock goes away with it.
        let lock = |f: &File| unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 };
        if let Some(path) = history::files(&self.dir)?.pop() {
            let size = std::fs::metadata(&path)?.len();
            if size < self.max_file() {
                // Not ours to append to (another user's)? Then a new file.
                if let Some(file) = open(&path).ok().filter(lock) {
                    self.current = Some((file, path, size));
                    return Ok(());
                }
            }
        }
        self.remove_oldest()?;
        let path = loop {
            let name = format!("{}-{}.log", Utc::now().format("%Y%m%dT%H%M%S%.3fZ"), std::process::id());
            let path = self.dir.join(name);
            if !path.exists() {
                break path;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let file = open(&path)?;
        lock(&file);
        self.current = Some((file, path, 0));
        Ok(())
    }

    /// Make room for one more file.
    fn remove_oldest(&self) -> std::io::Result<()> {
        let files = history::files(&self.dir)?;
        let size = |p: &PathBuf| std::fs::metadata(p).map_or(0, |m| m.len());
        let mut total: u64 = files.iter().map(size).sum();
        for path in &files {
            if total + self.max_file() <= self.max_total {
                break;
            }
            total -= size(path);
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: i64) -> DateTime<Local> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap().into()
    }

    /// The records so far, without their times.
    fn take(r: &mut Recorder) -> Vec<String> {
        let strip = |l: String| l.trim_end_matches('\n').split_once(' ').unwrap().1.to_string();
        r.lines.drain(..).map(strip).collect()
    }

    #[test]
    fn splits_output_into_lines_whatever_ends_them() {
        let mut r = Recorder::default();
        r.output(t(0), b"one\r\ntwo\n\nfour\r\r\n10%\r20%\r\n\x1b[31mred\x1b[0m\x07\n\rend");
        assert_eq!(take(&mut r), ["< one", "< two", "<", "< four", "< 10%", "< 20%", "< red\\x07"]);
        r.idle(t(0));
        assert!(take(&mut r).is_empty());
        r.idle(t(1));
        assert_eq!(take(&mut r), ["< end"]);
        // The rest of a line that was written early; no blank line in between.
        r.output(t(2), b"\r\nnext\n");
        assert_eq!(take(&mut r), ["< next"]);
    }

    #[test]
    fn keys_become_one_line_per_sender() {
        let mut r = Recorder::default();
        r.output(t(0), b"nsh> ");
        r.idle(t(5));
        for (i, k) in ["l", "s"].iter().enumerate() {
            r.input(t(6 + i as i64), "tether shell", k.as_bytes());
            r.output(t(6 + i as i64), k.as_bytes());
            r.idle(t(8));
        }
        r.input(t(9), "tether shell", b"\r");
        r.output(t(9), b"\r\nbin\r\n");
        assert_eq!(take(&mut r), ["< nsh>", "< ls", "> [tether shell] ls", "< bin"]);

        r.input(t(10), "a", b"rm ");
        r.input(t(11), "b", b"ps\r\n\n");
        r.input(t(12), "b", b"\x03");
        assert_eq!(take(&mut r), ["> [a] rm", "> [b] ps", "> [b] (Enter)", "> [b] \\x03"]);
    }

    #[test]
    fn passwords_and_binary_are_not_written_out() {
        let mut r = Recorder::default();
        r.output(t(0), b"login: ");
        r.input(t(1), "a", b"root\r");
        r.output(t(1), b"root\r\nPassword: ");
        r.idle(t(3));
        r.input(t(4), "a", b"hun");
        r.input(t(5), "a", b"ter2\r");
        r.output(t(6), b"\r\n# ");
        r.input(t(7), "a", b"ls\r");
        let lines = take(&mut r);
        assert!(!lines.concat().contains("hun"), "{lines:?}");
        assert!(lines.contains(&"> [a] (hidden: typed at a password prompt)".into()), "{lines:?}");
        assert!(lines.contains(&"> [a] ls".into()), "{lines:?}");

        r.input(t(8), "pty", &[0u8; 600]);
        r.input(t(8), "pty", &[0xffu8; 400]);
        r.idle(t(9));
        assert_eq!(take(&mut r), ["> [pty] (1000 bytes of binary data)"]);
    }

    #[test]
    fn shows_the_command_exec_was_given() {
        let line = r#"echo "TETHEREXECBE""G0123456789ab"; cd /x; ls; echo "TETHEREXECEN""D0123456789ab=$?""#;
        assert_eq!(unwrap_exec(line), "cd /x; ls");
        assert_eq!(unwrap_exec("echo hi"), "echo hi");
    }

    #[test]
    fn old_files_make_room_and_restarts_continue_the_last_one() {
        let dir = std::env::temp_dir().join(format!("tether-log-test-{}", uuid::Uuid::new_v4()));
        let mut f = Files::new(dir.clone(), 1000);
        for i in 0..100 {
            f.write(&mut vec![format!("{i:049}\n")]);
            // File names are by the millisecond.
            std::thread::sleep(Duration::from_millis(1));
        }
        let size = |p: &PathBuf| std::fs::metadata(p).unwrap().len();
        let files = history::files(&dir).unwrap();
        assert!(files.iter().map(size).sum::<u64>() <= 1000);
        assert!(files.len() > 5, "{files:?}");
        let last = std::fs::read_to_string(files.last().unwrap()).unwrap();
        assert!(last.ends_with("99\n"), "{last}");

        // While the first daemon is alive, a second one gets its own file.
        f.write(&mut vec!["first\n".into()]);
        let mut g = Files::new(dir.clone(), 1000);
        g.write(&mut vec!["second\n".into()]);
        let path = |f: &Files| f.current.as_ref().unwrap().1.clone();
        assert_ne!(path(&f), path(&g));
        let of_g = path(&g);
        drop(g);
        let mut h = Files::new(dir.clone(), 1000);
        h.write(&mut vec!["third\n".into()]);
        assert_eq!(path(&h), of_g);

        // Deleted underneath us: start over.
        std::fs::remove_dir_all(&dir).unwrap();
        h.write(&mut vec!["fourth\n".into()]);
        assert_eq!(std::fs::read_to_string(path(&h)).unwrap(), "fourth\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reads_back_the_newest_matches() {
        let dir = std::env::temp_dir().join(format!("tether-log-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in 0..2 {
            let text: String =
                (0..3).map(|i| format_record(t(file * 10 + i), OUTPUT, &format!("f{file} l{i}"))).collect();
            std::fs::write(dir.join(format!("{file}.log")), text).unwrap();
        }
        let all = || history::Query { max_bytes: 1 << 20, ..Default::default() };
        let get = |q| {
            let (text, more) = history::read(&dir, &q).unwrap();
            let texts = text.lines().map(|l| history::parse_record(l).unwrap().2.to_string());
            (texts.collect::<Vec<_>>().join(","), more)
        };
        assert_eq!(get(all()), ("f0 l0,f0 l1,f0 l2,f1 l0,f1 l1,f1 l2".into(), false));
        assert_eq!(get(history::Query { lines: Some(2), ..all() }), ("f1 l1,f1 l2".into(), true));
        assert_eq!(get(history::Query { lines: Some(6), ..all() }).1, false);
        let q = history::Query {
            since: Some(t(1).fixed_offset()),
            until: Some(t(10).fixed_offset()),
            grep: Some(Regex::new("l[01]$").unwrap()),
            ..all()
        };
        assert_eq!(get(q), ("f0 l1,f1 l0".into(), false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn understands_times_as_people_write_them() {
        let now = chrono::TimeZone::with_ymd_and_hms(&Local, 2027, 1, 3, 9, 0, 0).unwrap();
        let p = |s: &str| history::parse_time(s, now).map(|t| t.naive_local().to_string());
        assert_eq!(p("8h").unwrap(), "2027-01-03 01:00:00");
        assert_eq!(p("2d").unwrap(), "2027-01-01 09:00:00");
        assert_eq!(p("03:00").unwrap(), "2027-01-03 03:00:00");
        assert_eq!(p("23:30").unwrap(), "2027-01-02 23:30:00");
        assert_eq!(p("2027-01-02").unwrap(), "2027-01-02 00:00:00");
        assert_eq!(p("2027-01-02 04:05").unwrap(), "2027-01-02 04:05:00");
        assert!(p("2027-01-02T04:05:06+09:00").is_ok());
        for bad in ["", "h", "yesterday", "-5m", "é"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn device_ids_stay_inside_the_log_directory() {
        let base = Path::new("/l");
        assert_eq!(history::device_dir(base, "board 0"), Path::new("/l/board_0"));
        assert_eq!(history::device_dir(base, ".."), Path::new("/l/_"));
        assert_eq!(history::device_dir(base, "../x"), Path::new("/l/.._x"));
    }
}
