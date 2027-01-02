//! Keeps commands from scripts and agents off a line somebody is typing.
//!
//! The console has one input line. If a person has typed `rm -rf /data/` and
//! not pressed Enter yet, a command sent by someone else lands behind it, and
//! its line ending runs the whole thing. So every write to the device goes
//! through [`Typing`], which follows what interactive clients have typed and
//! can hold a command back until that line is finished.
//!
//! Nobody tells us whether the line is empty again, so there are two ways to
//! know: the keys themselves (Enter, or as many backspaces as characters), and
//! the console going to a new line and printing its prompt (Ctrl-C, leaving a
//! pager, a reboot). When in doubt the line counts as in use.

use std::io;
use std::time::Duration;

use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;

use crate::buffer::RingBuffer;
use crate::console::{self, strip_ansi_bytes};
use crate::serial::SerialWriter;

/// A prompt counts only after this much silence: the console may be about to
/// echo what was typed ahead while the previous command ran.
const SETTLE: Duration = Duration::from_millis(150);

/// How long to wait before telling the person that somebody is waiting.
const NOTICE_AFTER: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum WriteError {
    /// The line was still in use when the time was up. Nothing was sent.
    LineInUse,
    Io(io::Error),
}

#[derive(Default)]
pub struct Typing {
    /// Held across each write, so that no key slips in between the check and
    /// the command. Writes are serialised by the serial task anyway.
    line: Mutex<Line>,
    changed: Notify,
}

impl Typing {
    /// Write without waiting. `typed`: the bytes come from someone at a
    /// keyboard, so text without a line ending is a line in progress.
    pub async fn write(
        &self,
        writer: &SerialWriter,
        buffer: &RingBuffer,
        bytes: Vec<u8>,
        typed: bool,
    ) -> io::Result<u64> {
        let mut line = self.line.lock().await;
        self.write_locked(&mut line, writer, buffer, bytes, typed).await
    }

    /// Write once nobody is in the middle of a line, waiting up to `wait` for
    /// that. `on_wait` is called once if it takes noticeably long.
    pub async fn write_when_free(
        &self,
        writer: &SerialWriter,
        buffer: &RingBuffer,
        bytes: Vec<u8>,
        wait: Duration,
        on_wait: impl Fn(),
    ) -> Result<u64, WriteError> {
        let start = Instant::now();
        let deadline = start + wait;
        let mut notice_at = Some(start + NOTICE_AFTER);
        // The position at which a prompt has been showing for `SETTLE`.
        let mut settled_at = None;
        loop {
            // Subscribe before looking, so that no change is missed.
            let changed = self.changed.notified();
            let pushed = buffer.pushed();
            let state = {
                let mut line = self.line.lock().await;
                let mut state = line.state(buffer);
                if let State::AtPrompt(head) = state {
                    if settled_at == Some(head) {
                        *line = Line::default();
                        state = State::Free;
                    }
                }
                if state == State::Free {
                    return self
                        .write_locked(&mut line, writer, buffer, bytes, false)
                        .await
                        .map_err(WriteError::Io);
                }
                state
            };

            let now = Instant::now();
            // Even with no time to wait, give a prompt the time to settle.
            let (until, limit) = match state {
                State::AtPrompt(_) => (now + SETTLE, deadline.max(start + 3 * SETTLE)),
                _ => (notice_at.map_or(deadline, |t| t.min(deadline)), deadline),
            };
            if now >= limit {
                return Err(WriteError::LineInUse);
            }
            let quiet = tokio::select! {
                _ = changed => false,
                _ = pushed => false,
                _ = tokio::time::sleep_until(until) => true,
            };
            settled_at = match state {
                State::AtPrompt(head) if quiet => Some(head),
                _ => None,
            };
            if state == State::InUse && notice_at.is_some_and(|t| Instant::now() >= t) {
                notice_at = None;
                on_wait();
            }
        }
    }

    async fn write_locked(
        &self,
        line: &mut Line,
        writer: &SerialWriter,
        buffer: &RingBuffer,
        bytes: Vec<u8>,
        typed: bool,
    ) -> io::Result<u64> {
        // Note it first: if this task is cancelled mid-write, the bytes are on
        // their way all the same.
        let before = line.clone();
        line.note(&bytes, typed, buffer);
        let result = writer.write(bytes).await;
        if matches!(&result, Err(e) if e.kind() == io::ErrorKind::NotConnected) {
            *line = before;
        }
        self.changed.notify_waiters();
        result
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    InUse,
    /// The console shows a fresh prompt, with its output ending here.
    AtPrompt(u64),
}

/// The console's input line, as far as interactive clients have filled it.
#[derive(Debug, Clone, Default)]
struct Line {
    pending: Option<Pending>,
    escape: Escape,
    /// Where the output was when the last typed line was submitted at a shell
    /// prompt. A `> ` right after that asks for the rest of the command.
    submitted_at: Option<u64>,
}

#[derive(Debug, Clone)]
struct Pending {
    chars: usize,
    /// `chars` is all there is, with the cursor at the end.
    exact: bool,
    /// Where the output was when the line was started.
    start: u64,
    /// The prompt it was started at, if the console was at one.
    prompt: Option<String>,
    /// Started at a shell's prompt, so submitting it may bring up `> `.
    at_shell: bool,
}

/// Position inside an escape sequence; they can be split across writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    None,
    Started,
    Csi,
    Ss3,
}

impl Line {
    fn state(&self, buffer: &RingBuffer) -> State {
        if self.wants_more(buffer) {
            return State::InUse;
        }
        let Some(p) = &self.pending else { return State::Free };
        let (head, _) = buffer.snapshot_seqs();
        let Some(shown) = current_prompt(buffer) else { return State::InUse };
        let since = since(buffer, p.start);
        let fresh = match &p.prompt {
            // `board# echo $` looks like a prompt too, when Tab reprints it.
            Some(old) => {
                since.contains(&b'\n') && (shown == *old || !shown.starts_with(old.trim_end()))
            }
            // A pager or a boot menu may just overwrite its own line.
            None => since.iter().any(|b| matches!(b, b'\r' | b'\n')),
        };
        if fresh { State::AtPrompt(head) } else { State::InUse }
    }

    /// The shell shows `> `: the line just submitted isn't complete (an open
    /// quote, a here-document).
    fn wants_more(&self, buffer: &RingBuffer) -> bool {
        self.submitted_at.is_some_and(|at| {
            current_prompt(buffer).is_some_and(|p| p.trim() == ">")
                && since(buffer, at).iter().filter(|b| **b == b'\n').count() <= 1
        })
    }

    fn at_shell(&self, buffer: &RingBuffer) -> bool {
        current_prompt(buffer).is_some_and(|p| p.trim() != ">" || self.wants_more(buffer))
    }

    fn note(&mut self, bytes: &[u8], typed: bool, buffer: &RingBuffer) {
        if !typed {
            // Whatever was there is submitted along with it.
            if bytes.iter().any(|b| matches!(b, b'\r' | b'\n')) {
                *self = Self::default();
            }
            return;
        }
        if matches!(self.state(buffer), State::AtPrompt(_)) {
            self.pending = None; // these keys start a new line
        }
        for &b in bytes {
            self.key(b, buffer);
        }
    }

    fn key(&mut self, b: u8, buffer: &RingBuffer) {
        match std::mem::take(&mut self.escape) {
            Escape::None => {}
            Escape::Started => {
                match b {
                    b'[' => self.escape = Escape::Csi,
                    b'O' => self.escape = Escape::Ss3,
                    _ => self.edit(true, buffer), // Alt-something
                }
                return;
            }
            Escape::Csi if !(0x40..=0x7e).contains(&b) => {
                self.escape = Escape::Csi;
                return;
            }
            Escape::Csi | Escape::Ss3 => {
                match b {
                    b'A' | b'B' | b'~' => self.edit(true, buffer), // history, Delete, ...
                    b'C' | b'D' | b'H' | b'F' => self.edit(false, buffer), // cursor keys
                    // Not keys but the terminal answering the device, as when
                    // BusyBox asks for the cursor position at each prompt.
                    _ => {}
                }
                return;
            }
        }
        match b {
            b'\r' | b'\n' => {
                let at_shell = match self.pending.take() {
                    Some(p) => p.at_shell,
                    None => self.at_shell(buffer),
                };
                self.submitted_at = at_shell.then(|| buffer.snapshot_seqs().0);
            }
            0x1b => self.escape = Escape::Started,
            // Ctrl-C. Not every console drops the line, but those that do
            // print a new prompt.
            0x03 => {
                self.submitted_at = None;
                if let Some(p) = &mut self.pending {
                    p.start = buffer.snapshot_seqs().0;
                    p.prompt = None;
                    p.exact = false;
                }
            }
            0x08 | 0x7f => {
                if let Some(p) = &mut self.pending {
                    p.chars = p.chars.saturating_sub(1);
                    if p.exact && p.chars == 0 {
                        self.pending = None;
                    }
                }
            }
            // Ctrl-U empties the line, except on NuttX, which ignores it.
            0x15 => {
                let nsh = |p: &Pending| p.prompt.as_ref().is_some_and(|s| s.starts_with("nsh>"));
                if self.pending.as_ref().is_some_and(|p| p.exact && !nsh(p)) {
                    self.pending = None;
                }
            }
            // Ctrl-N, -P, -R and -Y can fill an empty line.
            0x0e | 0x10 | 0x12 | 0x19 => self.edit(true, buffer),
            0x00..=0x1f => self.edit(false, buffer),
            _ => {
                if self.pending.is_none() {
                    self.start(true, buffer);
                }
                let p = self.pending.as_mut().expect("just started");
                p.chars += 1;
                // Consoles disagree on what a backspace does to non-ASCII text.
                p.exact = b < 0x80 && p.exact;
            }
        }
    }

    /// A key that changes the line in a way we can't follow. `fills`: it can
    /// also put text on an empty line.
    fn edit(&mut self, fills: bool, buffer: &RingBuffer) {
        if let Some(p) = &mut self.pending {
            p.exact = false;
        } else if fills {
            self.start(false, buffer);
        }
    }

    fn start(&mut self, exact: bool, buffer: &RingBuffer) {
        self.pending = Some(Pending {
            chars: 0,
            exact,
            start: buffer.snapshot_seqs().0,
            prompt: current_prompt(buffer),
            at_shell: self.at_shell(buffer),
        });
    }
}

fn current_prompt(buffer: &RingBuffer) -> Option<String> {
    console::detect(&strip_ansi_bytes(&buffer.peek_before(u64::MAX, console::LOOK_BACK))).prompt
}

/// The output from `start` on, or the last part of it.
fn since(buffer: &RingBuffer, start: u64) -> Vec<u8> {
    let len = buffer.snapshot_seqs().0.saturating_sub(start) as usize;
    buffer.peek_before(u64::MAX, len.min(console::LOOK_BACK))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: &[u8] = b"boot log\r\nboard# ";

    /// Plays keys and output in order: `Ok` is typed, `Err` is printed.
    fn play(steps: &[Result<&str, &str>]) -> State {
        let buffer = RingBuffer::new(65536);
        buffer.push(PROMPT);
        let mut line = Line::default();
        for s in steps {
            match s {
                Ok(keys) => line.note(keys.as_bytes(), true, &buffer),
                Err(out) => buffer.push(out.as_bytes()),
            }
        }
        line.state(&buffer)
    }

    fn free(steps: &[Result<&str, &str>]) {
        assert_eq!(play(steps), State::Free, "{steps:?}");
    }
    fn in_use(steps: &[Result<&str, &str>]) {
        assert_eq!(play(steps), State::InUse, "{steps:?}");
    }
    fn at_prompt(steps: &[Result<&str, &str>]) {
        assert!(matches!(play(steps), State::AtPrompt(_)), "{steps:?}");
    }

    #[test]
    fn a_line_is_in_use_until_enter() {
        free(&[]);
        in_use(&[Ok("ls")]);
        in_use(&[Ok("ls"), Err("ls")]);
        free(&[Ok("ls"), Err("ls"), Ok("\r")]);
        free(&[Ok("ls\rpwd\r")]);
        in_use(&[Ok("ls\rpwd")]);
    }

    #[test]
    fn erasing_everything_frees_it() {
        free(&[Ok("ls\x7f\x08")]);
        in_use(&[Ok("ls\x7f")]);
        free(&[Ok("ls\x15")]);
        // The cursor was moved, so the count says nothing about what is left.
        in_use(&[Ok("ls\x1b[D\x7f\x7f")]);
        in_use(&[Ok("ls\x1b[D\x15")]);
        in_use(&[Ok("\u{d55c}\x7f\x7f\x7f")]);
    }

    #[test]
    fn ctrl_c_frees_it_once_the_console_shows_a_new_prompt() {
        in_use(&[Ok("ls"), Err("ls"), Ok("\x03")]);
        at_prompt(&[Ok("ls"), Err("ls"), Ok("\x03"), Err("^C\r\nboard# ")]);
        in_use(&[Ok("ls\x03"), Err("^C\r\nboard# "), Ok("echo $"), Err("echo $")]);
    }

    #[test]
    fn nuttx_ignores_ctrl_u() {
        in_use(&[Err("\r\nnsh> "), Ok("ls\x15")]);
    }

    #[test]
    fn log_output_and_completion_do_not_free_it() {
        in_use(&[Ok("ls"), Err("ls\r\n[ 12.3] wlan up\r\n")]);
        in_use(&[Ok("echo $\t"), Err("echo $\r\n$HOME $PATH\r\nboard# echo $")]);
    }

    #[test]
    fn recalling_history_uses_the_line() {
        in_use(&[Ok("\x1b[A"), Err("reboot")]);
        in_use(&[Ok("\x1b"), Ok("["), Ok("A")]);
        in_use(&[Ok("\x1b[A\x7f")]);
        free(&[Ok("\x1b[C"), Ok("\t")]);
    }

    #[test]
    fn answers_from_the_terminal_are_not_typing() {
        free(&[Ok("\x1b[24;80R"), Ok("\x1b[?62;22c"), Ok("\x1b[I")]);
    }

    #[test]
    fn single_keys_for_a_menu_or_pager_do_not_stick() {
        at_prompt(&[Err("\r\nHit any key to stop autoboot: 3"), Ok(" "), Err("\r\n=> ")]);
        at_prompt(&[Err("\r\n(END)"), Ok("q"), Err("\r\x1b[Kboard# ")]);
        at_prompt(&[Ok("ls"), Err("ls\r\nU-Boot 2025\r\n=> ")]); // rebooted
    }

    #[test]
    fn an_unfinished_quote_is_still_a_line() {
        in_use(&[Ok("echo \"a"), Ok("\r"), Err("\r\n> ")]);
        in_use(&[Ok("echo \"a"), Ok("\r"), Err("\r\n> "), Ok("b\r"), Err("b\r\n> ")]);
        at_prompt(&[
            Ok("echo \"a"), Ok("\r"), Err("\r\n> "), Ok("b"), Ok("\x03"), Err("^C\r\nboard# "),
        ]);
        // A monitor whose prompt really is `> `.
        free(&[Ok("go\r"), Err("\r\nmonitor\r\nready\r\n> "), Ok("\r"), Err("\r\n> ")]);
        free(&[Ok("go\r"), Err("\r\nmonitor\r\nready\r\n> "), Ok("x\r"), Err("x\r\n> ")]);
    }

    #[test]
    fn a_script_only_ever_ends_the_line() {
        let buffer = RingBuffer::new(1024);
        buffer.push(PROMPT);
        let mut line = Line::default();
        line.note(b"half", false, &buffer);
        assert_eq!(line.state(&buffer), State::Free);
        line.note(b"ls", true, &buffer);
        line.note(b"x", false, &buffer);
        assert_eq!(line.state(&buffer), State::InUse);
        line.note(b"\r", false, &buffer);
        assert_eq!(line.state(&buffer), State::Free);
    }
}
