//! Recognising the console from what it has printed.
//!
//! Used only to fill in what the operator left out of the `-D` spec (`shell=`,
//! `prompt=`). Purely passive: nothing is ever sent to the device to find out.

/// How much recent output to look at.
pub const LOOK_BACK: usize = 4096;

/// A longer last line is more likely output than a prompt.
const MAX_PROMPT_LEN: usize = 80;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detected {
    /// `"nsh"` or `"uboot"`; `None` when there is no sign of either.
    pub shell: Option<&'static str>,
    /// The prompt the console is sitting at, exactly as printed.
    pub prompt: Option<String>,
}

impl Detected {
    /// Fill in from what was seen `before` when the output now shows no prompt,
    /// as while a command is running. Only another prompt says otherwise.
    pub fn or_before(self, before: &Detected) -> Detected {
        let same = self.shell.is_none() || self.shell == before.shell;
        if self.prompt.is_none() && same { before.clone() } else { self }
    }
}

/// `recent` is the latest device output, with ANSI escapes already stripped.
pub fn detect(recent: &[u8]) -> Detected {
    let text = String::from_utf8_lossy(recent);
    let mut lines = text.rsplit(['\n', '\r']);
    let last = lines.next().unwrap_or("");
    let end = last.trim_end();

    let prompt = (end.len() > 1 || matches!(end, "#" | "$" | ">"))
        .then_some(last)
        .filter(|l| l.len() <= MAX_PROMPT_LEN && end.ends_with(['>', '#', '$']))
        .map(String::from);

    let shell = if last.starts_with("nsh>") {
        Some("nsh")
    } else if end.ends_with("=>") {
        Some("uboot")
    } else if prompt.is_some() {
        // At some other prompt now, whatever ran earlier (U-Boot, say).
        None
    } else {
        // Log output may have followed the prompt; go by the latest one.
        lines.find_map(|l| match l {
            _ if l.starts_with("nsh> ") => Some("nsh"),
            _ if l.starts_with("=> ") => Some("uboot"),
            _ => None,
        })
    };
    Detected { shell, prompt }
}

/// Strip CSI escapes plus single-character ESC sequences.
pub fn strip_ansi_bytes(input: &[u8]) -> Vec<u8> {
    strip_ansi_mapped(input).0
}

/// `strip_ansi_bytes`, plus the index in `input` of every byte kept.
pub fn strip_ansi_mapped(input: &[u8]) -> (Vec<u8>, Vec<usize>) {
    let mut out = Vec::with_capacity(input.len());
    let mut offsets = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == 0x1b {
            i += 1;
            if i >= input.len() { break; }
            if input[i] == b'[' {
                i += 1;
                while i < input.len() && !(0x40..=0x7e).contains(&input[i]) {
                    i += 1;
                }
                if i < input.len() { i += 1; }
            } else {
                i += 1;
            }
            continue;
        }
        out.push(input[i]);
        offsets.push(i);
        i += 1;
    }
    (out, offsets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(recent: &str, shell: Option<&'static str>, prompt: Option<&str>) {
        let want = Detected { shell, prompt: prompt.map(String::from) };
        assert_eq!(detect(recent.as_bytes()), want, "{recent:?}");
    }

    #[test]
    fn recognises_the_prompt_the_console_sits_at() {
        check("NuttShell (NSH)\r\nnsh> ", Some("nsh"), Some("nsh> "));
        check("U-Boot 2025\r\n=> ", Some("uboot"), Some("=> "));
        check("\r\nASAD SOC => ", Some("uboot"), Some("ASAD SOC => "));
        check("\r\nroot@board:~# ", None, Some("root@board:~# "));
        check("\r\n$ ", None, Some("$ "));
    }

    #[test]
    fn looks_past_log_output_and_half_typed_lines() {
        check("nsh> \r\n[ 12.3] wlan up\r\n", Some("nsh"), None);
        check("nsh> ls", Some("nsh"), None);
    }

    #[test]
    fn a_later_prompt_wins() {
        check("=> boot\r\nLinux version 6\r\n# ", None, Some("# "));
    }

    #[test]
    fn is_remembered_until_another_prompt_shows_up() {
        let nsh = detect(b"nsh> ");
        assert_eq!(detect(b"working\r\nworking").or_before(&nsh), nsh);
        assert_eq!(detect(b"nsh> ls").or_before(&nsh), nsh);
        let linux = detect(b"root@board:~# ");
        assert_eq!(linux.clone().or_before(&nsh), linux);
        let uboot = detect(b"=> boot\r\n");
        assert_eq!(uboot.clone().or_before(&nsh), uboot);
    }

    #[test]
    fn plain_output_is_not_a_prompt() {
        check("", None, None);
        check("booting...\r\n", None, None);
        check("login: ", None, None);
        check(&format!("{}>", "x".repeat(100)), None, None);
    }
}
