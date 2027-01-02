//! Client side of the JSON-RPC calls, and the errors they turn into.

use std::time::Duration;

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use tether_protocol::message::{ResponsePayload, RpcId};
use tether_protocol::{AttachParams, Message, NdjsonCodec, Request, Response};

/// Device output collected by a command that then failed.
#[derive(Debug, Clone, Default)]
pub struct Partial {
    /// ANSI-stripped, echo removed: what a successful call would have shown.
    pub output: String,
    pub truncated: bool,
    /// Where the output ends, for `log`/`expect --from-seq`.
    pub end_seq: Option<u64>,
}

#[derive(Debug)]
pub enum CliError {
    /// No match in time. The caller replaces `message` with one that names the
    /// pattern or explains why `exec` got no answer.
    Timeout { partial: Partial, message: String },
    /// `exec` / `pty -- CMD`: not a failure of tether, just a status to mirror.
    RemoteExit(u8),
    /// `exec` only: the command ran and its output was printed, but the console
    /// has no numeric status to report.
    UnknownExecStatus,
    DeviceDisconnected(String),
    BufferOverflow(Partial),
    LockContention(String),
    Unauthorized(String),
    /// The command line asks for something that can't work as given.
    Usage(String),
    Protocol(String),
    Connection(String),
}

impl CliError {
    /// `(exit code, name in --json, message)`; `None` for the variants that
    /// only carry an exit code.
    fn describe(&self) -> Option<(u8, &'static str, String)> {
        Some(match self {
            Self::RemoteExit(_) | Self::UnknownExecStatus => return None,
            Self::Usage(m) => (1, "usage", m.clone()),
            Self::Protocol(m) => (2, "protocol", format!("protocol error: {m}")),
            Self::Connection(m) => (3, "connection", m.clone()),
            Self::DeviceDisconnected(m) => (4, "device_disconnected", m.clone()),
            Self::BufferOverflow(_) => (
                5,
                "buffer_overflow",
                "buffer overflow: no match within the search window (1 MiB of output)".into(),
            ),
            Self::LockContention(m) => (6, "lock_contention", m.clone()),
            Self::Unauthorized(m) => (7, "unauthorized", format!("unauthorized: {m}")),
            Self::Timeout { message, .. } => (124, "timeout", message.clone()),
        })
    }

    /// Tell the user (stderr, plus an `{"error": ...}` object on stdout for
    /// `--json`) and return the exit code. Output the device produced before
    /// the failure goes to stdout either way: it usually says what went wrong.
    pub fn report(&self, json: bool) -> u8 {
        let Some((code, name, message)) = self.describe() else {
            return match self {
                Self::RemoteExit(code) => *code,
                _ => 8,
            };
        };
        let partial = match self {
            Self::Timeout { partial, .. } | Self::BufferOverflow(partial) => Some(partial),
            _ => None,
        };
        if json {
            let mut v = json!({"error": name, "message": message});
            if let Some(p) = partial {
                v["output"] = json!(p.output);
                v["truncated"] = json!(p.truncated);
                if let Some(seq) = p.end_seq {
                    v["end_seq"] = json!(seq);
                }
            }
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        } else if let Some(p) = partial.filter(|p| !p.output.is_empty()) {
            let end = if p.output.ends_with('\n') { "" } else { "\n" };
            print!("{}{end}", p.output);
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
        }
        eprintln!("tether: {}", message.strip_prefix("tether: ").unwrap_or(&message));
        code
    }
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        CliError::Connection(e.to_string())
    }
}

/// What is known about the console behind a device: from its `-D` spec, and
/// otherwise from what the daemon recognised in its output.
#[derive(Debug, Clone)]
pub struct Personality {
    /// "posix" | "uboot" | "nsh" | "none".
    pub shell: String,
    /// `prompt=` from the spec: a regex.
    pub prompt: Option<String>,
    /// The prompt the console was last seen at, verbatim. Only when `prompt`
    /// isn't configured.
    pub seen_prompt: Option<String>,
    /// Default line terminator ("lf" | "cr" | "crlf" | "none"), if any.
    pub newline: Option<String>,
}

impl Personality {
    /// Regex for the prompt, if there is anything to go by.
    pub fn prompt_regex(&self) -> Option<String> {
        if let Some(p) = &self.prompt {
            return Some(p.clone());
        }
        match &self.seen_prompt {
            // A plain prompt is redrawn after a CR for every key typed (ESP-IDF),
            // so there only a new line counts. Bash puts a CR in front of its
            // prompt when the command printed nothing (bracketed paste).
            Some(seen) if self.at_plain_prompt() || self.shell != "posix" => {
                Some(format!("(?m)^{}", regex::escape(seen)))
            }
            Some(seen) => Some(format!("(?m)^\\r?{}", seen_prompt_regex(seen))),
            None if self.shell == "nsh" => Some("(?m)^nsh> ".into()),
            None => None,
        }
    }

    /// Sitting at the prompt of something that isn't a shell with `echo`, `;`
    /// and `$?`: Zephyr, ESP-IDF, a vendor monitor.
    pub fn at_plain_prompt(&self) -> bool {
        let Some(seen) = &self.seen_prompt else { return false };
        let p = seen.trim();
        self.shell == "posix" && (p == "uart:~$" || (p.ends_with('>') && p.len() > 1))
    }

    pub fn from_row(d: &Value) -> Self {
        let text = |k: &str| d.get(k).and_then(|s| s.as_str()).map(String::from);
        let detected = text("detected_shell");
        // U-Boot and NSH both take a plain CR.
        let newline = text("newline").or_else(|| detected.is_some().then(|| "cr".into()));
        Self {
            shell: detected.or_else(|| text("shell")).unwrap_or_else(|| "posix".into()),
            prompt: text("prompt"),
            seen_prompt: text("detected_prompt"),
            newline,
        }
    }
}

/// Regex for a shell prompt seen as `seen`. In `root@board:/etc# ` the directory may
/// change with the very command whose end we are waiting for (`cd`).
fn seen_prompt_regex(seen: &str) -> String {
    let end = seen.trim_end();
    let dir = end
        .find([':', ' '])
        .filter(|&i| end[i + 1..].starts_with(['~', '/']) && end.ends_with(['#', '$']));
    match dir {
        Some(i) => {
            let sign = end[i + 1..].trim_end_matches(['#', '$']).trim_end().len() + i + 1;
            let (head, tail) = (regex::escape(&seen[..=i]), regex::escape(&seen[sign..]));
            format!("{head}[~/][^\\r\\n]*?{tail}")
        }
        None => regex::escape(seen),
    }
}

/// Look up a device's console personality via `status`. Best effort: anything
/// unexpected gives plain POSIX, and the command itself reports the problem.
///
/// If the device hasn't printed a single byte since the daemon started, there
/// is nothing to recognise it by, so press Enter once and look at the answer.
pub async fn fetch_personality<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    device_id: Option<&str>,
    session_id: &str,
) -> Personality
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let row = device_row(framed, next_id, device_id).await;
    let silent = row["buffer"]["head_seq"] == json!(0) && row["device"]["connected"] == json!(true);
    let p = Personality::from_row(&row["device"]);
    if !silent || p.prompt.is_some() || p.shell != "posix" {
        return p;
    }
    let enter = json!({"session_id": session_id, "data_text": "\r"});
    if call(framed, next_id, "send", enter).await.is_err() {
        return p;
    }
    let prompt = json!({
        "session_id": session_id, "pattern": r"[>#$] *\z", "strip_ansi": true, "timeout_ms": 600,
    });
    let _ = call(framed, next_id, "expect", prompt).await;
    Personality::from_row(&device_row(framed, next_id, device_id).await["device"])
}

/// The `status` row (`device`, `buffer`, `lock`, `sessions`) of one device, or
/// null.
pub async fn device_row<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    device_id: Option<&str>,
) -> Value
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let v = call(framed, next_id, "status", json!({})).await.unwrap_or_default();
    let want = device_id.or_else(|| v["default_device"].as_str());
    v["devices"]
        .as_array()
        .and_then(|rows| rows.iter().find(|d| d["id"].as_str() == want))
        .cloned()
        .unwrap_or_default()
}

/// Format the `-d <id>` fragment for hint messages: ` -d <id>` when a device
/// is targeted, empty otherwise. Keeps copy-pasteable hints correct in both
/// single- and multi-device daemons.
pub fn dflag_fragment(device_id: Option<&str>) -> String {
    match device_id {
        Some(id) => format!(" -d {id}"),
        None => String::new(),
    }
}

/// Attach a session against `device_id` (daemon default if `None`), with the
/// given replay policy, session `mode` (`"rw"` | `"ro"`), and a client
/// `label` shown in the daemon's `status`/`list-devices` session listings.
pub async fn attach<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    replay: &str,
    device_id: Option<&str>,
    mode: &str,
    label: &str,
) -> Result<String, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let p = AttachParams {
        session_id: None,
        mode: mode.into(),
        replay: tether_protocol::message::ReplaySpec::Named(replay.into()),
        label: Some(label.into()),
        flow_control: "drop_oldest".into(),
        device_id: device_id.map(|s| s.to_string()),
    };
    let v = call(framed, next_id, "attach", serde_json::to_value(p).unwrap()).await?;
    let id = v
        .get("session_id")
        .and_then(|s| s.as_str())
        .ok_or_else(|| CliError::Protocol("attach missing session_id".into()))?;
    Ok(id.to_string())
}

pub async fn call<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    method: &str,
    params: Value,
) -> Result<Value, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let id = *next_id;
    *next_id += 1;
    // Only a backstop against a daemon that stopped answering, so it has to
    // outlast whatever the daemon was asked to wait for.
    let asked = params.get("timeout_ms").and_then(|n| n.as_u64()).unwrap_or(0);
    let patience = Duration::from_millis(asked) + Duration::from_secs(120);
    let req = Request::new(RpcId::Number(id), method, params);
    framed
        .send(Message::Request(req))
        .await
        .map_err(|e| CliError::Connection(e.to_string()))?;
    loop {
        let msg = match tokio::time::timeout(patience, framed.next()).await {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => return Err(CliError::Protocol(format!("codec: {e}"))),
            Ok(None) => return Err(CliError::Connection("daemon closed connection".into())),
            Err(_) => {
                return Err(CliError::Connection(format!(
                    "no answer to `{method}` within {}s. If another client is holding the \
                     device (see `tether status`), try again when it is done",
                    patience.as_secs()
                )))
            }
        };
        if let Message::Response(Response { id: rid, payload, .. }) = msg {
            if rid != RpcId::Number(id) {
                continue;
            }
            return match payload {
                ResponsePayload::Ok { result } => Ok(result),
                ResponsePayload::Err { error } => {
                    Err(map_rpc_error(error.code, error.message, error.data))
                }
            };
        }
        // Ignore notifications.
    }
}

/// Same as `call`, but if the daemon replies `device_disconnected` and
/// `auto_reconnect` is true, transparently kicks `reconnect` and retries
/// the original RPC once. The `reconnect` method itself is excluded so
/// we don't recurse.
pub async fn call_or_retry<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    method: &str,
    params: Value,
    auto_reconnect: bool,
    device_id: Option<&str>,
) -> Result<Value, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let first = call(framed, next_id, method, params.clone()).await;
    if !auto_reconnect || method == "reconnect" {
        return first;
    }
    if !matches!(&first, Err(CliError::DeviceDisconnected(_))) {
        return first;
    }
    eprintln!("tether: device disconnected — attempting reconnect …");
    let mut p = json!({"wait": true, "timeout_ms": 10000});
    if let Some(d) = device_id {
        p["device_id"] = json!(d);
    }
    let recon = call(framed, next_id, "reconnect", p).await;
    match recon {
        Ok(v) if v.get("device_connected").and_then(|b| b.as_bool()).unwrap_or(false) => {
            eprintln!("tether: reconnected — retrying {method}");
            call(framed, next_id, method, params).await
        }
        Ok(_) => {
            eprintln!("tether: reconnect did not bring device back; failing");
            first
        }
        Err(e) => {
            eprintln!("tether: reconnect call failed: {e:?}");
            first
        }
    }
}

pub fn map_rpc_error(code: i32, msg: String, data: Option<Value>) -> CliError {
    use tether_protocol::error::ErrorCode as E;
    // A daemon older than `before` in the error data only sends raw bytes.
    let partial = || {
        let data = data.as_ref();
        let text = |k: &str| {
            let b64 = data?.get(k)?.as_str()?;
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        };
        Partial {
            output: text("before").or_else(|| text("buffered")).unwrap_or_default(),
            truncated: data.is_some_and(|d| d["truncated"] == json!(true)),
            end_seq: data.and_then(|d| d["buffered_seq_range"][1].as_u64()),
        }
    };
    if code == E::Timeout.as_i32() {
        CliError::Timeout { partial: partial(), message: msg }
    } else if code == E::DeviceDisconnected.as_i32() {
        CliError::DeviceDisconnected(msg)
    } else if code == E::BufferOverflow.as_i32() {
        CliError::BufferOverflow(partial())
    } else if code == E::LockContention.as_i32() {
        // The daemon's bare "lock contention" is what `--preempt fail` gets.
        CliError::LockContention(if msg == E::LockContention.message() {
            "another client is using the device (see `tether status`)".into()
        } else {
            msg
        })
    } else if code == E::AmbiguousDevice.as_i32() {
        CliError::Protocol(format!("rpc {code}: {msg} (-d <ID>)"))
    } else if code == E::Unauthorized.as_i32() {
        CliError::Unauthorized(msg)
    } else {
        CliError::Protocol(format!("rpc {code}: {msg}"))
    }
}

/// True when an RPC failed because the daemon doesn't know the method at all
/// (`-32601`) — i.e. a `tetherd` older than this client feature.
pub fn is_method_not_found(e: &CliError) -> bool {
    use tether_protocol::error::ErrorCode as E;
    matches!(e, CliError::Protocol(msg) if msg.starts_with(&format!("rpc {}: ", E::MethodNotFound.as_i32())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_matches_after_cd_and_a_bare_cr() {
        let hit = |seen: &str, now: &str| {
            let p = Personality {
                shell: "posix".into(),
                prompt: None,
                seen_prompt: Some(seen.into()),
                newline: None,
            };
            regex::Regex::new(&p.prompt_regex().unwrap()).unwrap().is_match(now)
        };
        assert!(hit("root@board:~# ", "\r\nroot@board:/etc# "));
        assert!(hit("pi@rpi:~ $ ", "\r\npi@rpi:/var/log $ "));
        assert!(hit("root@board:/a b# ", "root@board:~# "));
        assert!(!hit("root@board:~# ", "root@other:~# "));
        assert!(!hit("root@board:~# ", "root@board:/etc"));
        assert!(!hit("pi@rpi:~ $ ", "pi@rpi:/var#1 is a file"));
        assert!(hit("uart:~$ ", "uart:~$ "));
        assert!(hit("=> ", "\r\n=> "));
        assert!(!hit("# ", "a # b"));
        // Bash after a command without output; ESP-IDF while typing.
        assert!(hit("pi@rpi:~ $ ", "\r\n\rpi@rpi:/etc $ "));
        assert!(!hit("esp32> ", "\resp32> h"));
    }
}
