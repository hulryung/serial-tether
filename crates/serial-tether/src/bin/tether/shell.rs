//! The interactive shell.

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use tether_protocol::message::{ResponsePayload, RpcId};
use tether_protocol::{Message, NdjsonCodec, Notification, Request, SendParams};

use crate::output::output_lines_suffix;
use crate::reset::esp32_line_hint;
use crate::rpc::CliError;

/// Ids from here on belong to requests made by Ctrl-A escapes.
const FIRST_ESCAPE_ID: i64 = 1 << 40;

/// Interactive raw-mode shell. Spins up:
/// - a sender task that drains an mpsc channel of outgoing JSON-RPC messages,
/// - a reader task that turns incoming `data` notifications into stdout writes,
/// - a stdin reader thread (blocking) that pushes raw bytes into a channel.
///
/// The main async loop pulls stdin chunks, scans for the Ctrl-A escape, and
/// sends keystrokes to the device as `send` RPCs. RAII guard restores the
/// terminal mode on any exit path (including panic).
pub async fn shell_loop<S>(
    framed: Framed<S, NdjsonCodec>,
    session_id: String,
    device_id: Option<String>,
) -> Result<(), CliError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use std::io::{IsTerminal as _, Write as _};

    /// Restores terminal mode whenever this guard drops (Ok, Err, or panic).
    struct RawModeGuard {
        active: bool,
    }
    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            if self.active {
                let _ = disable_raw_mode();
                eprint!("\r\n");
            }
        }
    }

    let is_tty = std::io::stdin().is_terminal();
    let _guard = if is_tty {
        enable_raw_mode().map_err(|e| CliError::Connection(format!("raw mode: {e}")))?;
        RawModeGuard { active: true }
    } else {
        // Piped stdin (scripts, tests) — skip raw mode but everything else works.
        RawModeGuard { active: false }
    };

    if is_tty {
        eprint!(
            "\r\n[tether shell — Ctrl-A Q quit, Ctrl-A B/D/R/L (break/dtr/rts/lines), Ctrl-A C/V (config/ports), Ctrl-A ? help]\r\n\r\n"
        );
    }

    let (mut sink, mut source) = framed.split();
    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();

    // Sender task: serialise outgoing messages to the daemon.
    let sender = tokio::spawn(async move {
        while let Some(msg) = msg_rx.recv().await {
            if sink.send(msg).await.is_err() {
                break;
            }
        }
    });

    // Side channel for RPC responses sent in reaction to in-shell escapes
    // (Ctrl-A C, Ctrl-A V). Notifications still go to stdout/stderr; responses
    // are forwarded here so the escape handler can await the result.
    let (resp_tx, mut resp_rx) = tokio::sync::mpsc::unbounded_channel::<tether_protocol::Response>();

    // Reader task: stream `data` notifications for our session straight to
    // stdout, and surface `device` (dis|re)connect events to stderr.
    let target = session_id.clone();
    let mut reader = tokio::spawn(async move {
        let mut last_note: Option<std::time::Instant> = None;
        // What the current line of output looks like, to show it again below a note.
        let mut current_line: Vec<u8> = Vec::new();
        while let Some(item) = source.next().await {
            let Ok(msg) = item else { break };
            let msg = match msg {
                Message::Response(r) => {
                    let id = match r.id {
                        RpcId::Number(n) => n,
                        RpcId::Text(_) => continue,
                    };
                    if id >= FIRST_ESCAPE_ID {
                        let _ = resp_tx.send(r);
                    } else if let ResponsePayload::Err { error } = r.payload {
                        // Keystrokes that went nowhere. One note per burst.
                        if last_note.is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(2)) {
                            eprint!("\r\n[not sent: {}]\r\n", error.message);
                        }
                        last_note = Some(std::time::Instant::now());
                    }
                    continue;
                }
                other => other,
            };
            let Message::Notification(Notification { method, params, .. }) = msg else {
                continue;
            };
            if method == "device" {
                if let Some(p) = params {
                    let kind = p.get("kind").and_then(|s| s.as_str()).unwrap_or("?");
                    let detail = p.get("detail").and_then(|s| s.as_str()).unwrap_or("");
                    if kind == "typing_wait" {
                        eprint!("\r\n[{detail}]\r\n");
                        let mut stdout = std::io::stdout().lock();
                        let _ = stdout.write_all(&current_line);
                        let _ = stdout.flush();
                    } else if detail.is_empty() {
                        eprint!("\r\n[device {kind}]\r\n");
                    } else {
                        eprint!("\r\n[device {kind}: {detail}]\r\n");
                    }
                }
                continue;
            }
            if method != "data" {
                continue;
            }
            {
                let Some(p) = params else { continue };
                if let Some(sid) = p.get("session_id").and_then(|s| s.as_str()) {
                    if sid != target {
                        continue;
                    }
                }
                if let Some(b64) = p.get("data").and_then(|s| s.as_str()) {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                        match bytes.iter().rposition(|b| *b == b'\n') {
                            Some(i) => current_line = bytes[i + 1..].to_vec(),
                            None => current_line.extend_from_slice(&bytes),
                        }
                        if current_line.len() > 4096 {
                            current_line.clear();
                        }
                        let mut stdout = std::io::stdout().lock();
                        let _ = stdout.write_all(&bytes);
                        let _ = stdout.flush();
                    }
                }
            }
        }
    });

    // Stdin reader thread (blocking). Pushes chunks into an mpsc.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Read;
        let stdin = std::io::stdin();
        let mut handle = stdin.lock();
        let mut buf = [0u8; 4096];
        loop {
            match handle.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    // `send`s and the requests behind Ctrl-A escapes are numbered apart, so the
    // reader knows which responses somebody is waiting for.
    let mut next_id: i64 = FIRST_ESCAPE_ID;
    let mut send_id: i64 = 1_000_000;
    let mut escape_pending = false;
    // Fallback for toggling with Ctrl-A D / R when the daemon is too old to
    // report the lines. Both are conventionally asserted on a fresh port.
    let mut dtr_on = true;
    let mut rts_on = true;

    // Helper closure: send a chunk of bytes via the message channel.
    let send_bytes = |bytes: &[u8], next_id: &mut i64| -> bool {
        if bytes.is_empty() {
            return true;
        }
        let p = SendParams {
            session_id: session_id.clone(),
            data: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            data_text: None,
            eat_echo: false,
            typed: true,
            typing_wait_ms: None,
        };
        let id = *next_id;
        *next_id += 1;
        let req = Request::new(RpcId::Number(id), "send", serde_json::to_value(p).unwrap());
        msg_tx.send(Message::Request(req)).is_ok()
    };

    // Name this shell's device in `params`; a multi-device daemon insists.
    let target = |mut params: Value| {
        if let Some(d) = &device_id {
            params["device_id"] = json!(d);
        }
        params
    };

    let print_help = || {
        eprint!(
            "\r\n[Ctrl-A Q  : quit]\r\n\
             [Ctrl-A C  : show serial config]\r\n\
             [Ctrl-A V  : list available ports]\r\n\
             [Ctrl-A B  : send BREAK]\r\n\
             [Ctrl-A D  : toggle DTR]\r\n\
             [Ctrl-A R  : toggle RTS]\r\n\
             [Ctrl-A L  : show modem status lines]\r\n\
             [Ctrl-A ?  : help]\r\n\
             [Ctrl-A ^A : send literal Ctrl-A]\r\n\r\n"
        );
    };

    // Pretty-print a `set_device`-style result inside the raw-mode shell.
    let print_config_inline = |device: &Value| {
        let baud = device.get("baud").and_then(|n| n.as_u64()).unwrap_or(0);
        let data_bits = device.get("data_bits").and_then(|n| n.as_u64()).unwrap_or(8);
        let parity = device.get("parity").and_then(|s| s.as_str()).unwrap_or("none");
        let stop_bits = device.get("stop_bits").and_then(|n| n.as_u64()).unwrap_or(1);
        let flow = device.get("flow_control").and_then(|s| s.as_str()).unwrap_or("none");
        let parity_letter = parity
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or('?');
        eprint!(
            "\r\n[config: {baud} {data_bits}{parity_letter}{stop_bits} flow={flow}]\r\n"
        );
    };

    let print_ports_inline = |ports: &[Value]| {
        if ports.is_empty() {
            eprint!("\r\n[no serial ports detected]\r\n");
            return;
        }
        eprint!("\r\n[ports]\r\n");
        for port in ports {
            let path = port.get("path").and_then(|s| s.as_str()).unwrap_or("?");
            let kind = port.get("kind").and_then(|s| s.as_str()).unwrap_or("unknown");
            let desc = port
                .get("product")
                .and_then(|s| s.as_str())
                .or_else(|| port.get("manufacturer").and_then(|s| s.as_str()))
                .unwrap_or("");
            if desc.is_empty() {
                eprint!("  {path}  ({kind})\r\n");
            } else {
                eprint!("  {path}  ({kind})  {desc}\r\n");
            }
        }
        eprint!("\r\n");
    };

    let mut daemon_gone = false;
    'main: loop {
        let chunk = tokio::select! {
            chunk = stdin_rx.recv() => match chunk {
                Some(chunk) => chunk,
                None => break,
            },
            _ = &mut reader => {
                daemon_gone = true;
                break;
            }
        };
        let mut buffer: Vec<u8> = Vec::with_capacity(chunk.len());
        for &b in &chunk {
            if escape_pending {
                escape_pending = false;
                match b {
                    b'q' | b'Q' => {
                        if !buffer.is_empty() {
                            let _ = send_bytes(&buffer, &mut send_id);
                        }
                        break 'main;
                    }
                    0x01 => buffer.push(0x01), // literal Ctrl-A
                    b'?' | b'h' | b'H' => print_help(),
                    b'c' | b'C' => {
                        // Flush any keystrokes accumulated before the escape so
                        // they don't get mixed into the post-escape output.
                        if !buffer.is_empty() {
                            let _ = send_bytes(&buffer, &mut send_id);
                            buffer.clear();
                        }
                        let id = next_id; next_id += 1;
                        let req = Request::new(RpcId::Number(id), "status", json!({}));
                        let _ = msg_tx.send(Message::Request(req));
                        match recv_response_for(id, &mut resp_rx, std::time::Duration::from_millis(2000)).await {
                            Some(ResponsePayload::Ok { result }) => {
                                // `device` is the default one; ours is in the list.
                                let device = device_id
                                    .as_deref()
                                    .and_then(|want| {
                                        result["devices"].as_array()?.iter().find(|d| d["id"] == want)
                                    })
                                    .map_or(&result["device"], |row| &row["device"])
                                    .clone();
                                print_config_inline(&device);
                            }
                            Some(ResponsePayload::Err { error }) => {
                                eprint!("\r\n[config error: {}]\r\n", error.message);
                            }
                            None => eprint!("\r\n[config: timeout]\r\n"),
                        }
                    }
                    b'v' | b'V' => {
                        if !buffer.is_empty() {
                            let _ = send_bytes(&buffer, &mut send_id);
                            buffer.clear();
                        }
                        let id = next_id; next_id += 1;
                        let req = Request::new(RpcId::Number(id), "list_ports", json!({}));
                        let _ = msg_tx.send(Message::Request(req));
                        match recv_response_for(id, &mut resp_rx, std::time::Duration::from_millis(2000)).await {
                            Some(ResponsePayload::Ok { result }) => {
                                let empty = Vec::<Value>::new();
                                let ports = result
                                    .get("ports")
                                    .and_then(|p| p.as_array())
                                    .unwrap_or(&empty);
                                print_ports_inline(ports);
                            }
                            Some(ResponsePayload::Err { error }) => {
                                eprint!("\r\n[list_ports error: {}]\r\n", error.message);
                            }
                            None => eprint!("\r\n[list_ports: timeout]\r\n"),
                        }
                    }
                    b'b' | b'B' => {
                        if !buffer.is_empty() {
                            let _ = send_bytes(&buffer, &mut send_id);
                            buffer.clear();
                        }
                        let id = next_id; next_id += 1;
                        let req = Request::new(
                            RpcId::Number(id),
                            "send_break",
                            target(json!({"duration_ms": 250})),
                        );
                        let _ = msg_tx.send(Message::Request(req));
                        match recv_response_for(id, &mut resp_rx, std::time::Duration::from_millis(2000)).await {
                            Some(ResponsePayload::Ok { .. }) => {
                                eprint!("\r\n[break: 250ms]\r\n");
                            }
                            Some(ResponsePayload::Err { error }) => {
                                eprint!("\r\n[break error: {}]\r\n", error.message);
                            }
                            None => eprint!("\r\n[break: timeout]\r\n"),
                        }
                    }
                    b'd' | b'D' | b'r' | b'R' => {
                        if !buffer.is_empty() {
                            let _ = send_bytes(&buffer, &mut send_id);
                            buffer.clear();
                        }
                        // Someone else may have moved the lines (`tether reset`,
                        // another shell), so toggle what is really there.
                        let id = next_id; next_id += 1;
                        let req = Request::new(RpcId::Number(id), "read_modem_status", target(json!({})));
                        let _ = msg_tx.send(Message::Request(req));
                        if let Some(ResponsePayload::Ok { result }) =
                            recv_response_for(id, &mut resp_rx, std::time::Duration::from_millis(2000)).await
                        {
                            dtr_on = result.get("dtr").and_then(|b| b.as_bool()).unwrap_or(dtr_on);
                            rts_on = result.get("rts").and_then(|b| b.as_bool()).unwrap_or(rts_on);
                        }
                        let (name, method, on) = if matches!(b, b'd' | b'D') {
                            ("DTR", "set_dtr", &mut dtr_on)
                        } else {
                            ("RTS", "set_rts", &mut rts_on)
                        };
                        let want = !*on;
                        let id = next_id; next_id += 1;
                        let req = Request::new(RpcId::Number(id), method, target(json!({"on": want})));
                        let _ = msg_tx.send(Message::Request(req));
                        match recv_response_for(id, &mut resp_rx, std::time::Duration::from_millis(2000)).await {
                            Some(ResponsePayload::Ok { .. }) => {
                                *on = want;
                                eprint!("\r\n[{name}: {}]\r\n", if want { "asserted" } else { "deasserted" });
                                if let Some(hint) = esp32_line_hint(dtr_on, rts_on) {
                                    eprint!("[note: {hint}]\r\n");
                                }
                            }
                            Some(ResponsePayload::Err { error }) => {
                                eprint!("\r\n[{name} error: {}]\r\n", error.message);
                            }
                            None => eprint!("\r\n[{name}: timeout]\r\n"),
                        }
                    }
                    b'l' | b'L' => {
                        if !buffer.is_empty() {
                            let _ = send_bytes(&buffer, &mut send_id);
                            buffer.clear();
                        }
                        let id = next_id; next_id += 1;
                        let req = Request::new(
                            RpcId::Number(id),
                            "read_modem_status",
                            target(json!({})),
                        );
                        let _ = msg_tx.send(Message::Request(req));
                        match recv_response_for(id, &mut resp_rx, std::time::Duration::from_millis(2000)).await {
                            Some(ResponsePayload::Ok { result }) => {
                                let bit = |k: &str| result.get(k).and_then(|b| b.as_bool()).unwrap_or(false);
                                let m = |b| if b { "1" } else { "0" };
                                eprint!(
                                    "\r\n[lines: CTS={} DSR={} RI={} DCD={}{}]\r\n",
                                    m(bit("cts")), m(bit("dsr")), m(bit("ri")), m(bit("dcd")),
                                    output_lines_suffix(&result)
                                );
                            }
                            Some(ResponsePayload::Err { error }) => {
                                eprint!("\r\n[lines error: {}]\r\n", error.message);
                            }
                            None => eprint!("\r\n[lines: timeout]\r\n"),
                        }
                    }
                    other => {
                        eprint!("\r\n[unknown escape: Ctrl-A {}]\r\n", other as char);
                    }
                }
            } else if b == 0x01 {
                escape_pending = true;
            } else {
                buffer.push(b);
            }
        }
        if !buffer.is_empty() && !send_bytes(&buffer, &mut send_id) {
            break;
        }
    }

    // Cleanup: drop sender (flushes remaining), then await tasks.
    drop(msg_tx);
    let _ = sender.await;
    reader.abort();
    if daemon_gone {
        return Err(CliError::Connection("the daemon closed the connection".into()));
    }
    Ok(())
}

/// Pull responses off `resp_rx` until we see one whose id matches the request
/// we just sent, or `timeout` elapses. Foreign responses (e.g. an in-flight
/// `send` ack from the shell loop) are discarded. Returns `None` on timeout
/// or channel close.
pub async fn recv_response_for(
    want_id: i64,
    resp_rx: &mut tokio::sync::mpsc::UnboundedReceiver<tether_protocol::Response>,
    timeout: std::time::Duration,
) -> Option<ResponsePayload> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            return None;
        }
        match tokio::time::timeout(remain, resp_rx.recv()).await {
            Ok(Some(resp)) => match &resp.id {
                RpcId::Number(n) if *n == want_id => return Some(resp.payload),
                _ => continue, // foreign response — keep waiting
            },
            _ => return None,
        }
    }
}
