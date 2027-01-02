//! The log file's location and format, and reading it back.
//!
//! Compiled into both binaries: `tetherd` writes the files and serves them
//! over `read_log`; `tether` reads them itself when no daemon is running.
//!
//! One record per line, so that `grep` and `less` work on it directly:
//!
//! ```text
//! 2027-01-03T03:12:45.123+09:00 < Kernel panic - not syncing
//! 2027-01-03T08:30:02.410+09:00 > [tether exec kim@mac] dmesg
//! 2027-01-03T08:31:10.007+09:00 * disconnected: EOF
//! ```
#![allow(dead_code)] // each binary uses its own half

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, TimeZone};

/// From the device.
pub const OUTPUT: char = '<';
/// To the device; the text starts with `[sender] `.
pub const INPUT: char = '>';
/// Something tetherd did or noticed.
pub const EVENT: char = '*';

/// Where logs go unless `--log-dir` / `TETHER_LOG_DIR` says otherwise. `None`
/// if there is no home directory to put them in.
pub fn default_dir() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(dir) = var("TETHER_LOG_DIR") {
        return Some(dir);
    }
    if cfg!(target_os = "macos") {
        return Some(var("HOME")?.join("Library/Logs/tether"));
    }
    let state = var("XDG_STATE_HOME").or_else(|| Some(var("HOME")?.join(".local/state")))?;
    Some(state.join("tether/log"))
}

/// The directory of one device's log files.
pub fn device_dir(base: &Path, device_id: &str) -> PathBuf {
    let safe: String = device_id
        .chars()
        .map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' })
        .collect();
    // `.` and `..` would leave the directory.
    base.join(if safe.chars().all(|c| c == '.') { "_".into() } else { safe })
}

/// A device's log files, oldest first: their names start with the time.
pub fn files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .collect();
    v.sort();
    Ok(v)
}

pub fn format_record(at: DateTime<Local>, kind: char, text: &str) -> String {
    let at = at.to_rfc3339_opts(SecondsFormat::Millis, false);
    format!("{} {text}", format_args!("{at} {kind}")).trim_end().to_string() + "\n"
}

/// `(time, kind, text)` of one line, without its newline.
pub fn parse_record(line: &str) -> Option<(DateTime<FixedOffset>, char, &str)> {
    let (at, rest) = line.split_once(' ')?;
    let kind = rest.chars().next()?;
    Some((DateTime::parse_from_rfc3339(at).ok()?, kind, rest[kind.len_utf8()..].trim_start_matches(' ')))
}

#[derive(Default)]
pub struct Query {
    pub since: Option<DateTime<FixedOffset>>,
    pub until: Option<DateTime<FixedOffset>>,
    pub grep: Option<regex::Regex>,
    /// At most this many records; the newest win.
    pub lines: Option<usize>,
    pub max_bytes: usize,
}

/// The newest matching records, oldest first, and whether older ones were left
/// out.
pub fn read(dir: &Path, q: &Query) -> std::io::Result<(String, bool)> {
    let mut out: VecDeque<String> = VecDeque::new();
    let mut bytes = 0;
    for path in files(dir)?.into_iter().rev() {
        // A file that was last written before `since` has nothing for us.
        let written = std::fs::metadata(&path).and_then(|m| m.modified()).map(DateTime::<Local>::from);
        if let (Ok(written), Some(since)) = (written, q.since) {
            if written < since {
                continue;
            }
        }
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            // Rotated away since we listed the directory.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for line in String::from_utf8_lossy(&data).lines().rev() {
            let Some((at, _, _)) = parse_record(line) else { continue };
            if q.since.is_some_and(|t| at < t)
                || q.until.is_some_and(|t| at > t)
                || q.grep.as_ref().is_some_and(|re| !re.is_match(line))
            {
                continue;
            }
            bytes += line.len() + 1;
            if q.lines.is_some_and(|n| out.len() >= n) || bytes > q.max_bytes {
                return Ok((Vec::from(out).concat(), true));
            }
            out.push_front(format!("{line}\n"));
        }
    }
    Ok((Vec::from(out).concat(), false))
}

/// A point in time as people write it: `90s`, `30m`, `8h`, `2d` (ago),
/// `03:00` (the last time it was that), `2027-01-03`, `2027-01-03 03:00`, or
/// RFC 3339.
pub fn parse_time(s: &str, now: DateTime<Local>) -> Result<DateTime<FixedOffset>, String> {
    let s = s.trim();
    let bad = || {
        format!("can't read {s:?} as a time; use 30m, 8h, 2d, 03:00, \"2027-01-03 03:00\" or RFC 3339")
    };
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t);
    }
    let local = |t: NaiveDateTime| {
        Local.from_local_datetime(&t).earliest().map(|t| t.fixed_offset()).ok_or_else(bad)
    };
    if let Some((i, unit)) = s.char_indices().last() {
        let secs = match unit {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => 0,
        };
        if let (1.., Ok(n)) = (secs, s[..i].trim().parse::<u32>()) {
            let ago = chrono::Duration::seconds(i64::from(n) * secs);
            return Ok((now.checked_sub_signed(ago).ok_or_else(bad)?).fixed_offset());
        }
    }
    for f in ["%H:%M", "%H:%M:%S"] {
        if let Ok(t) = NaiveTime::parse_from_str(s, f) {
            let today = now.date_naive();
            let at = local(today.and_time(t))?;
            return if at <= now { Ok(at) } else { local(today.pred_opt().ok_or_else(bad)?.and_time(t)) };
        }
    }
    for f in ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(s, f) {
            return local(t);
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| bad()).and_then(|d| local(d.and_time(NaiveTime::MIN)))
}
