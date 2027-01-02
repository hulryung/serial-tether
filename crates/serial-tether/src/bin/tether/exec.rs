//! `tether exec`: framing a command so its output and status can be read back.

use std::io::IsTerminal;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::output::apply_newline;
use crate::rpc::Personality;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramingKind {
    /// Begin/end markers on one line; needs `echo`, `;` and `$?`.
    Posix,
    /// A marker line after the command, for NuttX.
    Nsh,
    /// No shell: the prompt ends the output, and there is no status.
    Prompt,
}

/// How one `exec` goes over the wire.
pub struct Framing {
    pub kind: FramingKind,
    /// What to send, without the final line terminator.
    pub send: String,
    /// Regex that ends the output.
    pub until: String,
    marker: String,
    cmd: String,
    /// Regex for the prompt (`Nsh` only).
    prompt: String,
}

impl Framing {
    /// `Err` when the console is known to have no shell and no prompt either.
    pub fn choose(cmd: &str, p: &Personality, newline: &str) -> Result<Self, ()> {
        let kind = match p.shell.as_str() {
            "nsh" => FramingKind::Nsh,
            "none" if p.prompt.is_some() => FramingKind::Prompt,
            "none" => return Err(()),
            _ if p.at_plain_prompt() => FramingKind::Prompt,
            _ => FramingKind::Posix,
        };
        let prompt = p.prompt_regex().unwrap_or_default();
        let (send, until, marker) = match kind {
            FramingKind::Posix => wrap_exec_command(cmd),
            FramingKind::Nsh => wrap_exec_command_nsh(cmd, newline),
            FramingKind::Prompt => (cmd.to_string(), prompt.clone(), String::new()),
        };
        Ok(Self { kind, send, until, marker, cmd: cmd.to_string(), prompt })
    }

    /// Print a finished `exec`; returns the device's status if it has one.
    pub fn print_result(&self, mut v: Value, force_json: bool) -> Option<u8> {
        match self.kind {
            FramingKind::Posix => {}
            FramingKind::Nsh => extract_nsh_output(&mut v, &self.cmd, &self.marker, &self.prompt),
            FramingKind::Prompt => v["match"] = json!(""),
        }
        print_exec_result(&v, &self.marker, force_json)
    }

    /// The command's own output in what arrived before a timeout.
    pub fn partial_output(&self, printed: &str) -> String {
        match self.kind {
            FramingKind::Posix => match after_marker_line(printed, &self.marker) {
                // Not even the begin marker: at most our own line, echoed.
                out if out.len() == printed.len() => printed
                    .split_inclusive('\n')
                    .filter(|l| !l.contains(&self.send))
                    .collect(),
                out => out.to_string(),
            },
            FramingKind::Nsh => {
                nsh_output(printed, &self.cmd, &self.marker, &self.prompt, false).to_string()
            }
            FramingKind::Prompt => printed.to_string(),
        }
    }
}

/// What follows the line with the (evaluated) begin marker, or everything if
/// the marker isn't there. Drops the echoed command, even if the device
/// terminal wrapped it over several lines.
fn after_marker_line<'a>(raw: &'a str, marker: &str) -> &'a str {
    if marker.is_empty() {
        return raw;
    }
    let Some(pos) = raw.find(marker) else { return raw };
    raw[pos..].split_once('\n').map_or("", |(_, rest)| rest)
}

/// Wrap a user command so the device shell brackets its output with two unique
/// markers and reports the command's exit status. Returns `(wrapped_command,
/// end_regex, begin_marker)`.
///
/// Each marker is split by an empty-string quote (`BE""G`) in the *typed* form,
/// so the shell's echo of the command line can never contain the marker
/// contiguously — only the shell's *evaluated* output does. The caller keeps
/// only the bytes *between* the begin marker's line and the end marker, which
/// makes the extraction immune to terminal line-wrapping of the echoed command
/// (a long command that wraps at the device's column width would otherwise leak
/// into the output). The random tag makes an accidental match in real command
/// output effectively impossible.
pub fn wrap_exec_command(cmd: &str) -> (String, String, String) {
    use uuid::Uuid;
    let tag = Uuid::new_v4().simple().to_string();
    let tag = &tag[..12];
    let begin_print = format!("TETHEREXECBEG{tag}");
    let begin_typed = format!("TETHEREXECBE\"\"G{tag}");
    let end_typed = format!("TETHEREXECEN\"\"D{tag}");
    // `$?` is expanded *inside* the echo argument, so it still reflects
    // `<cmd>`'s status without a temp variable. Dropping the old `__trc=$?`
    // assignment is what makes this work on U-Boot hush (which has no bare
    // variable assignment: `__trc=0` became `Unknown command '__trc=0'` and
    // clobbered `$?`), while remaining correct on POSIX shells.
    let wrapped = format!("echo \"{begin_typed}\"; {cmd}; echo \"{end_typed}=$?\"");
    // Detection stays tolerant: match the marker with *any* non-space status
    // token (a shell that doesn't expand `$?` leaves it literal, e.g. U-Boot's
    // `$__trc`/`$?` or PowerShell's `True`/`False`). The status is parsed as an
    // integer separately in `print_exec_result`; a non-numeric token yields an
    // unknown exit code rather than a hang. `\S+` (not `\S*`) avoids matching
    // the bare `=` before the status byte has arrived.
    let end_re = format!(r"TETHEREXECEND{tag}=(\S+)");
    (wrapped, end_re, begin_print)
}

/// `exec` framing for NuttX's NSH (`shell=nsh`). Same return shape as
/// `wrap_exec_command`, but the marker closes the output only.
///
/// The one-line wrapper can't work there. NSH reads at most `CONFIG_LINE_MAX`
/// bytes per line (64 or 80 by default) and runs whatever fits as soon as the
/// buffer is full, which cuts the wrapper in two. Small builds also leave out
/// `CONFIG_NSH_ARGCAT`, and then `$?` is expanded only as an argument of its
/// own. So the command goes out unwrapped, followed by a short
/// `echo <marker> $?` on its own line, in the same write so that no other
/// client gets in between. The echo of that typed line can't match: the
/// pattern wants the marker at the start of a line.
pub fn wrap_exec_command_nsh(cmd: &str, newline: &str) -> (String, String, String) {
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let marker = format!("TETHER{}", &tag[..8]);
    let first = apply_newline(cmd.to_string(), newline);
    let wrapped = format!("{first}echo {marker} $?");
    let end_re = format!(r"(?m)^{marker} \S+[\r\n]");
    (wrapped, end_re, marker)
}

/// Reduce the `before` of an NSH `exec` to the command's own output, and
/// rewrite `match` to the `marker=status` form `print_exec_result` parses.
fn extract_nsh_output(v: &mut Value, cmd: &str, marker: &str, prompt: &str) {
    let b64 = base64::engine::general_purpose::STANDARD;
    let raw = b64.decode(v["before"].as_str().unwrap_or("")).unwrap_or_default();
    let raw = String::from_utf8_lossy(&raw);
    let out = nsh_output(&raw, cmd, marker, prompt, v["truncated"] == json!(true));
    let status = v["match"]
        .as_str()
        .and_then(|m| m.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    v["before"] = json!(b64.encode(out));
    v["match"] = json!(format!("{marker}={status}"));
}

/// The command's own output in an NSH `exec`, which looks like this:
///
/// ```text
/// <cmd>\r\n<output>nsh> ESC[Kecho <marker> $?\r\n
/// ```
fn nsh_output<'a>(
    raw: &'a str,
    cmd: &str,
    marker: &str,
    prompt: &str,
    truncated: bool,
) -> &'a str {
    let mut out = raw;

    // Tail: the typed status line, then the prompt it was typed at.
    if let Some(pos) = out.rfind(&format!("echo {marker}")) {
        out = &out[..pos];
        out = out.strip_suffix("\x1b[K").unwrap_or(out);
        if let Ok(re) = regex::Regex::new(&format!(r"(?:{prompt})\s*\z")) {
            if let Some(m) = re.find(out) {
                out = &out[..m.start()];
            }
        }
    }
    // Head: everything through the echoed command line. When the daemon
    // truncated the output, the echo is already gone.
    if !truncated {
        let mut end = 0;
        for line in out.split_inclusive('\n') {
            end += line.len();
            if line.trim_end().ends_with(cmd.trim_end()) {
                out = &out[end..];
                break;
            }
        }
    }

    out
}

/// Print an `exec` result and return the device-side exit code, or `None` when
/// the shell did not report a numeric status (e.g. a non-POSIX console left the
/// `$?` token literal). In JSON mode emits `{output, exit_code, duration_ms,
/// truncated}` with `exit_code: null` for the unknown case — never a fabricated
/// `0`. Otherwise the captured output goes to stdout verbatim and a one-line
/// summary goes to stderr when it's a TTY or the command failed; an unknown
/// status also prints a one-line hint pointing at the non-POSIX guide.
/// `begin_marker` brackets the start of the real output (everything before and
/// including its line is the echoed command and is discarded).
pub fn print_exec_result(v: &Value, begin_marker: &str, force_json: bool) -> Option<u8> {
    let before_b64 = v.get("before").and_then(|s| s.as_str()).unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(before_b64)
        .unwrap_or_default();
    let raw = String::from_utf8_lossy(&bytes);
    let output = after_marker_line(&raw, begin_marker);
    // match_text looks like `TETHEREXECEND<tag>=<status>`; pull the trailing
    // token and parse it as an integer. A non-numeric token (a shell that
    // didn't expand `$?`) is an *unknown* status — never silently 0.
    let match_text = v.get("match").and_then(|s| s.as_str()).unwrap_or("");
    let exit_code: Option<u8> = match_text
        .rsplit_once('=')
        .and_then(|(_, n)| n.trim().parse::<i64>().ok())
        .map(|n| n.clamp(0, 255) as u8);
    let truncated = v.get("truncated").and_then(|b| b.as_bool()).unwrap_or(false);
    let duration_ms = v.get("duration_ms").and_then(|n| n.as_u64());

    if force_json {
        let mut obj = serde_json::Map::new();
        obj.insert("output".into(), json!(output));
        // null (not 0) when the device didn't report a numeric status.
        obj.insert("exit_code".into(), json!(exit_code));
        if let Some(d) = duration_ms {
            obj.insert("duration_ms".into(), json!(d));
        }
        obj.insert("truncated".into(), json!(truncated));
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(obj)).unwrap_or_default()
        );
        return exit_code;
    }

    print!("{output}");
    if !output.is_empty() && !output.ends_with('\n') {
        println!();
    }
    match exit_code {
        None => {
            eprintln!(
                "tether: device shell did not report a numeric status \
                 (non-POSIX console?) — see docs/EXEC_NONPOSIX_SHELLS.md"
            );
        }
        Some(code) if code != 0 || truncated || std::io::stderr().is_terminal() => {
            let mut summary = format!("[exit {code}");
            if let Some(d) = duration_ms {
                summary.push_str(&format!(", {d}ms"));
            }
            if truncated {
                match v.get("original_bytes").and_then(|n| n.as_u64()) {
                    Some(orig) => summary.push_str(&format!(", truncated from {orig}B")),
                    None => summary.push_str(", truncated"),
                }
            }
            summary.push(']');
            eprintln!("{summary}");
        }
        Some(_) => {}
    }
    exit_code
}

/// Why an `exec` got no end marker, and what to do about it. Judged by what the
/// device did print, most specific reason first.
pub fn exec_timeout_hint(
    timeout_ms: u32,
    printed: &str,
    framing: &Framing,
    personality: &Personality,
    dflag: &str,
    cmd: &str,
) -> String {
    let head = format!("exec timed out after {timeout_ms}ms");
    // `TETHEREXECEND<tag>=` arrived, but without a status after it.
    let end_marker = framing.marker.replace("TETHEREXECBEG", "TETHEREXECEND") + "=";
    if framing.kind == FramingKind::Posix && printed.contains(&end_marker) {
        return format!(
            "{head}: the command ran, but the device shell did not report a numeric status \
             (non-POSIX console?). See docs/EXEC_NONPOSIX_SHELLS.md"
        );
    }
    let looks_like_nsh = printed.contains("nsh> ") || printed.contains("nsh: ");
    if framing.kind == FramingKind::Posix && looks_like_nsh {
        return format!(
            "{head}: this is a NuttX shell (NSH), which wasn't known until now. Run the command \
             again: tether recognises the console from here on. To fix it for good, start the \
             daemon with `shell=nsh` on this device."
        );
    }
    let waiting_at = printed.trim_end().rsplit(['\n', '\r']).next().unwrap_or("");
    if waiting_at.ends_with("login:") || waiting_at.ends_with("Password:") {
        return format!(
            "{head}: the device is waiting for a login, and took the command for a name or a \
             password. Log in first, with `tether{dflag}`, and run it again."
        );
    }
    // Once the begin marker was printed, the shell did understand the wrapper.
    let started = framing.kind == FramingKind::Posix && printed.contains(&framing.marker);
    if started && personality.shell == "uboot" {
        return format!(
            "{head}: the command is still running. Raise --timeout-ms for slow commands. U-Boot \
             drops what is typed while it is busy, so wait for its prompt before the next one \
             (`tether{dflag} log`)."
        );
    }
    if !started && (printed.contains("Unknown command") || personality.shell == "uboot") {
        return format!(
            "{head}: this looks like U-Boot without the hush parser, which `exec` needs.\n  \
             Use: tether{dflag} run \"{cmd}\" -u \"=> \" --newline cr\n  \
             See docs/EXEC_NONPOSIX_SHELLS.md"
        );
    }
    if printed.trim().is_empty() {
        return format!(
            "{head}: the device printed nothing. It may be off, hung, or at another baud rate \
             (`tether{dflag} config`)."
        );
    }
    format!(
        "{head}: the command is still running, or the device is not at a shell prompt. \
         Raise --timeout-ms, or look at the console with `tether{dflag} log`."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_exec_command_is_unified_and_hush_safe() {
        let (wrapped, end_re, begin) = wrap_exec_command("mdio list");
        // The old `__trc=$?` temp assignment is gone — that's what broke hush.
        assert!(
            !wrapped.contains("__trc"),
            "wrapper must not use a temp var: {wrapped}"
        );
        // Status is captured by expanding `$?` inside the end echo's argument.
        assert!(wrapped.contains("=$?\""), "wrapper must echo =$?: {wrapped}");
        assert!(wrapped.contains("mdio list"));
        // Split-quote markers in the *typed* form, contiguous in the regex.
        assert!(wrapped.contains("TETHEREXECBE\"\"G"));
        assert!(wrapped.contains("TETHEREXECEN\"\"D"));
        assert!(begin.starts_with("TETHEREXECBEG"));
        // Tolerant end regex: any non-space status token, not just digits.
        assert!(end_re.contains("=(\\S+)"), "end regex should be tolerant: {end_re}");
    }

    #[test]
    fn timeout_hint_tells_busy_and_login_from_a_missing_parser() {
        let hint = |shell: &str, printed: &str| {
            let p = Personality {
                shell: shell.into(),
                prompt: None,
                seen_prompt: None,
                newline: None,
            };
            let f = Framing::choose("sleep 8", &p, "cr").unwrap();
            let printed = printed.replace("BEGIN", &f.marker);
            exec_timeout_hint(5000, &printed, &f, &p, "", "sleep 8")
        };
        assert!(hint("uboot", "echo ...\r\nBEGIN\r\n").contains("still running"));
        assert!(hint("uboot", "Unknown command 'echo'\r\n=> ").contains("hush parser"));
        assert!(hint("posix", "echo ...\r\nPassword: ").contains("waiting for a login"));
        assert!(hint("posix", "Login incorrect\r\nboard login: ").contains("waiting for a login"));
        assert!(hint("posix", "BEGIN\r\nUnknown command\r\n").contains("still running"));
    }

    #[test]
    fn print_exec_result_reports_unknown_status_as_none() {
        // A non-numeric status token (shell left `$?` literal) must be None,
        // never a fabricated 0.
        let tag = "abc123abc123";
        let before = base64::engine::general_purpose::STANDARD
            .encode(format!("TETHEREXECBEG{tag}\nhello\n"));
        let v = json!({
            "before": before,
            "match": format!("TETHEREXECEND{tag}=$__trc"),
        });
        assert_eq!(
            print_exec_result(&v, &format!("TETHEREXECBEG{tag}"), true),
            None
        );

        // A numeric status parses back to that code.
        let v_ok = json!({
            "before": base64::engine::general_purpose::STANDARD
                .encode(format!("TETHEREXECBEG{tag}\nhello\n")),
            "match": format!("TETHEREXECEND{tag}=42"),
        });
        assert_eq!(
            print_exec_result(&v_ok, &format!("TETHEREXECBEG{tag}"), true),
            Some(42)
        );
    }
}
