//! One arm per subcommand, run against a connected daemon.

use std::time::Duration;

use base64::Engine as _;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use tether_protocol::{
    ExpectParams, HelloParams, Message, NdjsonCodec, Notification, RunParams, SendParams, UntilSpec,
};

use crate::cli::*;
use crate::connect::{interactive_allowed, maybe_pick_device};
use crate::exec::*;
use crate::output::*;
#[cfg(unix)]
use crate::pty::{pty_session, PtyOptions};
use crate::reset::*;
use crate::rpc::*;
use crate::shell::shell_loop;

pub async fn run_with_stream<S>(mut framed: Framed<S, NdjsonCodec>, mut cli: Cli) -> Result<(), CliError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut next_id: i64 = 1;

    call(
        &mut framed,
        &mut next_id,
        "hello",
        serde_json::to_value(HelloParams {
            protocol_version: tether_protocol::PROTOCOL_VERSION.to_string(),
            client: tether_protocol::ClientInfo {
                name: "tether".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                kind: "agent".into(),
            },
            auth_token: cli.auth_token.clone(),
        })
        .unwrap(),
    )
    .await?;

    let cmd = cli.cmd.clone().unwrap_or(Cmd::Shell { from: "now".into() });

    // Convenience: a multi-device daemon with no `-d` selected. In an
    // interactive terminal, let the user pick which device to act on; otherwise
    // leave `device_id` unset so the per-command `AmbiguousDevice` error fires
    // (preserving scripted behavior). Skipped for commands that don't target a
    // device (status / list-devices / ports).
    if cli.device_id.is_none() && command_needs_device(&cmd) {
        let interactive = interactive_allowed(cli.no_interactive);
        if let Some(id) = maybe_pick_device(&mut framed, &mut next_id, interactive).await? {
            eprintln!("tether: using device `{id}`.");
            cli.device_id = Some(id);
        }
    }

    match cmd {
        Cmd::Status => {
            let mut v = call(&mut framed, &mut next_id, "status", json!({})).await?;
            // The status RPC is daemon-wide; `device`/`buffer` in the reply
            // describe the *default* device. When the user targeted a device
            // with `-d`, swap in that device's row so `-d board1 status`
            // (and the documented `--json | jq .device.path` recipe) reports
            // the device they asked about, not the default.
            if let Some(want) = &cli.device_id {
                let row = v
                    .get("devices")
                    .and_then(|a| a.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .find(|d| d.get("id").and_then(|s| s.as_str()) == Some(want.as_str()))
                    })
                    .cloned();
                match row {
                    Some(row) => {
                        if let Some(obj) = v.as_object_mut() {
                            if let Some(dev) = row.get("device") {
                                obj.insert("device".into(), dev.clone());
                            }
                            if let Some(buf) = row.get("buffer") {
                                obj.insert("buffer".into(), buf.clone());
                            }
                            if let Some(lock) = row.get("lock") {
                                obj.insert("lock".into(), lock.clone());
                            }
                            if let Some(sessions) = row.get("sessions") {
                                obj.insert("sessions".into(), sessions.clone());
                            }
                        }
                    }
                    None => {
                        let known: Vec<String> = v
                            .get("devices")
                            .and_then(|a| a.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|d| d.get("id").and_then(|s| s.as_str()))
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        return Err(CliError::Protocol(format!(
                            "device {want:?} not found (daemon has: {})",
                            known.join(", ")
                        )));
                    }
                }
            }
            print_json_or_pairs(&v, cli.json);
        }
        Cmd::Send { data, base64: is_b64, newline } => {
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", "tether").await?;
            let mut p = SendParams {
                session_id: session_id.clone(),
                data: None,
                data_text: None,
                eat_echo: false,
            };
            if is_b64 {
                p.data = Some(data);
            } else {
                p.data_text = Some(apply_newline(data, &newline));
            }
            let v = call_or_retry(
                &mut framed,
                &mut next_id,
                "send",
                serde_json::to_value(p).unwrap(),
                cli.auto_reconnect,
            )
            .await?;
            print_json_or_pairs(&v, cli.json);
        }
        Cmd::Expect {
            pattern,
            timeout_ms,
            literal,
            strip_ansi,
            max_output_bytes,
        } => {
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", "tether").await?;
            let p = ExpectParams {
                session_id,
                pattern: pattern.clone(),
                regex: !literal,
                timeout_ms: Some(timeout_ms),
                strip_ansi,
                strip_echo: None,
                from_seq: None,
                max_bytes: None,
                max_output_bytes: Some(max_output_bytes),
            };
            match call_or_retry(
                &mut framed,
                &mut next_id,
                "expect",
                serde_json::to_value(p).unwrap(),
                cli.auto_reconnect,
            )
            .await
            {
                Ok(v) => print_match_result(&v, cli.json),
                Err(e @ CliError::Timeout(_)) => {
                    eprintln!(
                        "tether: timeout after {timeout_ms}ms waiting for {pattern:?}"
                    );
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        Cmd::Run {
            data,
            until,
            timeout_ms,
            literal,
            strip_ansi,
            strip_echo,
            max_output_bytes,
            preempt,
            newline,
        } => {
            // Fill in `-u` and `--newline` from the device's console
            // personality when the caller omitted them.
            let personality =
                fetch_personality(&mut framed, &mut next_id, cli.device_id.as_deref()).await;
            let until = match until.or_else(|| personality.prompt.clone()) {
                Some(u) => u,
                None => {
                    let dflag = dflag_fragment(cli.device_id.as_deref());
                    return Err(CliError::Connection(format!(
                        "tether: run needs a --until/-u pattern (none given and the device has \
                         no `prompt=` configured).\n  \
                         e.g. tether{dflag} run \"{data}\" -u \"<prompt-regex>\"\n  \
                         or set `prompt=` on the device (see -D / daemon config)."
                    )));
                }
            };
            // Line terminator: explicit flag, else the device default, else
            // `none` (run's historical default).
            let newline = newline
                .or_else(|| personality.newline.clone())
                .unwrap_or_else(|| "none".to_string());
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", "tether").await?;
            let p = RunParams {
                session_id,
                data: None,
                data_text: Some(apply_newline(data, &newline)),
                until: UntilSpec {
                    pattern: until.clone(),
                    regex: !literal,
                    strip_ansi,
                },
                timeout_ms: Some(timeout_ms),
                preempt,
                strip_echo,
                max_bytes: None,
                max_output_bytes: Some(max_output_bytes),
            };
            match call_or_retry(
                &mut framed,
                &mut next_id,
                "run",
                serde_json::to_value(p).unwrap(),
                cli.auto_reconnect,
            )
            .await
            {
                Ok(v) => print_match_result(&v, cli.json),
                Err(e @ CliError::Timeout(_)) => {
                    eprintln!(
                        "tether: timeout after {timeout_ms}ms waiting for {until:?}"
                    );
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        Cmd::Exec {
            data,
            timeout_ms,
            strip_ansi,
            max_output_bytes,
            preempt,
            newline,
        } => {
            let personality =
                fetch_personality(&mut framed, &mut next_id, cli.device_id.as_deref()).await;
            let dflag = dflag_fragment(cli.device_id.as_deref());
            // shell=none is a raw/non-shell console: `exec` can't work there.
            // Fail fast with the run/send/expect recipe instead of hanging
            // until the timeout on an end marker that will never appear.
            if personality.shell == "none" {
                return Err(CliError::Connection(format!(
                    "tether: device is configured `shell=none` (raw/non-shell console) — \
                     `exec` needs a shell.\n  \
                     Use: tether{dflag} run \"{data}\" -u \"<prompt-regex>\" --newline cr\n  \
                     or:  tether{dflag} send \"...\" --newline cr  then  \
                     tether{dflag} expect \"<pattern>\""
                )));
            }
            // Line terminator. U-Boot must use CR only: its CLI runs a command
            // per CR and repeats the previous command on a bare LF, so CRLF
            // double-executes. Force `cr` there regardless of the flag (warn if
            // the caller asked for something else). Otherwise honor the flag,
            // then the device default, then `cr`.
            let newline = if personality.shell == "uboot" {
                if let Some(n) = &newline {
                    if n != "cr" {
                        eprintln!(
                            "tether: shell=uboot forces --newline cr (ignoring --newline {n}; \
                             crlf/lf double-execute U-Boot's CLI)"
                        );
                    }
                }
                "cr".to_string()
            } else {
                newline
                    .or_else(|| personality.newline.clone())
                    .unwrap_or_else(|| "cr".to_string())
            };
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", "tether").await?;
            let nsh = personality.shell == "nsh";
            let (wrapped, until, begin_marker) = if nsh {
                wrap_exec_command_nsh(&data, &newline)
            } else {
                wrap_exec_command(&data)
            };
            let p = RunParams {
                session_id,
                data: None,
                data_text: Some(apply_newline(wrapped, &newline)),
                until: UntilSpec {
                    pattern: until,
                    regex: true,
                    strip_ansi,
                },
                timeout_ms: Some(timeout_ms),
                preempt,
                // We bracket the output with begin/end markers and slice
                // between them client-side, so the daemon's first-line echo
                // stripping (which breaks on wrapped command lines) is off.
                strip_echo: false,
                max_bytes: None,
                max_output_bytes: Some(max_output_bytes),
            };
            match call_or_retry(
                &mut framed,
                &mut next_id,
                "run",
                serde_json::to_value(p).unwrap(),
                cli.auto_reconnect,
            )
            .await
            {
                Ok(mut v) => {
                    if nsh {
                        extract_nsh_output(
                            &mut v,
                            &data,
                            &begin_marker,
                            personality.prompt.as_deref(),
                        );
                    }
                    // Mirror the device command's status, ssh-style: Some(0) ok,
                    // Some(n) → that code, None → unknown (non-POSIX status).
                    return match print_exec_result(&v, &begin_marker, cli.json) {
                        Some(0) => Ok(()),
                        Some(code) => Err(CliError::RemoteExit(code)),
                        None => Err(CliError::UnknownExecStatus),
                    };
                }
                Err(CliError::Timeout(buffered)) => {
                    exec_timeout_hint(
                        timeout_ms,
                        buffered.as_deref(),
                        &begin_marker,
                        &personality,
                        &dflag,
                        &data,
                    );
                    return Err(CliError::Timeout(buffered));
                }
                Err(e) => return Err(e),
            }
        }
        Cmd::Tail { from } => {
            let session_id = attach(&mut framed, &mut next_id, &from, cli.device_id.as_deref(), "rw", "tether").await?;
            tail_loop(&mut framed, &session_id).await?;
        }
        Cmd::Shell { from } => {
            let session_id = attach(&mut framed, &mut next_id, &from, cli.device_id.as_deref(), "rw", "tether").await?;
            shell_loop(framed, session_id, cli.device_id.clone()).await?;
            return Ok(());
        }
        Cmd::Ports => {
            let v = call(&mut framed, &mut next_id, "list_ports", json!({})).await?;
            print_ports(&v, cli.json);
        }
        // Handled in `run()` before any connection; arm kept for exhaustiveness.
        Cmd::Agents => print!("{AGENTS_GUIDE}"),
        Cmd::Config {
            baud,
            data_bits,
            parity,
            stop_bits,
            flow_control,
        } => {
            let any = baud.is_some()
                || data_bits.is_some()
                || parity.is_some()
                || stop_bits.is_some()
                || flow_control.is_some();
            if !any {
                // Read-only: pull current device info from `status`. Pick the
                // targeted device out of the `devices` array (falling back to
                // the daemon's default) so `-d <id>` shows the right port.
                let v = call(&mut framed, &mut next_id, "status", json!({})).await?;
                let want = cli.device_id.clone().or_else(|| {
                    v.get("default_device").and_then(|s| s.as_str()).map(String::from)
                });
                let device = v
                    .get("devices")
                    .and_then(|a| a.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .find(|d| d.get("id").and_then(|s| s.as_str()) == want.as_deref())
                    })
                    .and_then(|d| d.get("device").cloned())
                    .or_else(|| v.get("device").cloned())
                    .unwrap_or(json!({}));
                print_device_config(&device, cli.json);
            } else {
                let mut p = serde_json::Map::new();
                if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
                if let Some(v) = baud { p.insert("baud".into(), json!(v)); }
                if let Some(v) = data_bits { p.insert("data_bits".into(), json!(v)); }
                if let Some(v) = parity { p.insert("parity".into(), json!(v)); }
                if let Some(v) = stop_bits { p.insert("stop_bits".into(), json!(v)); }
                if let Some(v) = flow_control { p.insert("flow_control".into(), json!(v)); }
                let v = call(&mut framed, &mut next_id, "set_device", Value::Object(p)).await?;
                let device = v.get("device").cloned().unwrap_or(json!({}));
                print_device_config(&device, cli.json);
            }
        }
        Cmd::Reconnect { nowait, timeout_ms } => {
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            p.insert("wait".into(), json!(!nowait));
            p.insert("timeout_ms".into(), json!(timeout_ms));
            let v = call(&mut framed, &mut next_id, "reconnect", Value::Object(p)).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                let reconnected = v.get("reconnected").and_then(|b| b.as_bool()).unwrap_or(false);
                let connected = v.get("device_connected").and_then(|b| b.as_bool()).unwrap_or(false);
                if connected {
                    eprintln!("tether: device reopened");
                } else if reconnected {
                    eprintln!("tether: reconnect succeeded but device state is uncertain");
                } else {
                    let reason = v.get("reason").and_then(|s| s.as_str());
                    match reason {
                        Some(r) => eprintln!(
                            "tether: reconnect requested but device is still disconnected after {timeout_ms}ms ({r})"
                        ),
                        None => eprintln!(
                            "tether: reconnect requested but device is still disconnected after {timeout_ms}ms"
                        ),
                    }
                    return Err(CliError::DeviceDisconnected);
                }
            }
        }
        Cmd::ListDevices => {
            let v = call(&mut framed, &mut next_id, "list_devices", json!({})).await?;
            print_device_list(&v, cli.json);
        }
        Cmd::Break { duration_ms } => {
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            p.insert("duration_ms".into(), json!(duration_ms));
            let v = call(&mut framed, &mut next_id, "send_break", Value::Object(p)).await?;
            print_json_or_pairs(&v, cli.json);
        }
        Cmd::Dtr { state } => {
            let on = state == "on";
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            p.insert("on".into(), json!(on));
            let v = call(&mut framed, &mut next_id, "set_dtr", Value::Object(p)).await?;
            print_json_or_pairs(&v, cli.json);
        }
        Cmd::Rts { state } => {
            let on = state == "on";
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            p.insert("on".into(), json!(on));
            let v = call(&mut framed, &mut next_id, "set_rts", Value::Object(p)).await?;
            print_json_or_pairs(&v, cli.json);
        }
        Cmd::Lines => {
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            let v = call(&mut framed, &mut next_id, "read_modem_status", Value::Object(p)).await?;
            print_modem_status(&v, cli.json);
        }
        Cmd::Reset { esp32, esp32_run, esp32_usb, seq } => {
            let spec = match seq {
                Some(s) => s,
                None if esp32 => RESET_ESP32_DOWNLOAD.to_string(),
                None if esp32_run => RESET_ESP32_RUN.to_string(),
                None if esp32_usb => RESET_ESP32_USB_DOWNLOAD.to_string(),
                None => {
                    return Err(CliError::Connection(
                        "tether reset: say how — --esp32-run (reboot), --esp32 or --esp32-usb \
                         (download mode), or --seq \"dtr=0+rts=1 wait=100 dtr=0+rts=0\".\n\
                         (Line state 1=asserted, 0=deasserted; wait=<ms>.)"
                            .into(),
                    ));
                }
            };
            run_reset_sequence(&mut framed, &mut next_id, cli.device_id.as_deref(), &spec).await?;
            eprintln!("tether: reset sequence complete");
        }
        Cmd::Pty { link, read_only, lock, exec } => {
            #[cfg(unix)]
            return pty_session(
                framed,
                next_id,
                PtyOptions {
                    device_id: cli.device_id.clone(),
                    link_arg: link,
                    read_only,
                    lock,
                    exec,
                    force_json: cli.json,
                },
            )
            .await;
            #[cfg(not(unix))]
            {
                let _ = (framed, next_id, link, read_only, lock, exec, cli.json);
                return Err(CliError::Connection(
                    "tether pty requires a Unix host".into(),
                ));
            }
        }
        Cmd::Disconnect => {
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            let v = call(&mut framed, &mut next_id, "disconnect_device", Value::Object(p)).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                eprintln!("tether: device disconnected (auto-reconnect paused)");
            }
        }
        Cmd::Connect => {
            let mut p = serde_json::Map::new();
            if let Some(d) = &cli.device_id { p.insert("device_id".into(), json!(d)); }
            let v = call(&mut framed, &mut next_id, "connect_device", Value::Object(p)).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                let connected = v.get("connected").and_then(|b| b.as_bool()).unwrap_or(false);
                if connected {
                    eprintln!("tether: device reopened");
                } else {
                    eprintln!("tether: connect requested but device is still closed");
                }
            }
        }
        Cmd::Sync { idle_ms, timeout_ms } => {
            // Nudge the console with its configured line terminator (CR by
            // default, which suits U-Boot and most serial shells).
            let personality =
                fetch_personality(&mut framed, &mut next_id, cli.device_id.as_deref()).await;
            let nudge = apply_newline(String::new(), personality.newline.as_deref().unwrap_or("cr"));
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", "tether").await?;
            call(
                &mut framed,
                &mut next_id,
                "send",
                serde_json::to_value(SendParams {
                    session_id: session_id.clone(),
                    data: None,
                    data_text: Some(nudge),
                    eat_echo: false,
                })
                .unwrap(),
            )
            .await?;
            // Wait for `idle_ms` of silence (capped by `timeout_ms`).
            let prompt = sync_until_idle(&mut framed, &mut next_id, &session_id, idle_ms, timeout_ms)
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&json!({
                    "prompt_candidate": prompt,
                })).unwrap());
            } else {
                println!("{}", prompt);
            }
        }
    }
    Ok(())
}

pub async fn tail_loop<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    session_id: &str,
) -> Result<(), CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    while let Some(item) = framed.next().await {
        let msg = item.map_err(|e| CliError::Protocol(e.to_string()))?;
        if let Message::Notification(Notification { method, params, .. }) = msg {
            match method.as_str() {
                "data" => {
                    if let Some(p) = params {
                        if let Some(sid) = p.get("session_id").and_then(|s| s.as_str()) {
                            if sid != session_id {
                                continue;
                            }
                        }
                        if let Some(b64) = p.get("data").and_then(|s| s.as_str()) {
                            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                stdout.write_all(&bytes).ok();
                                stdout.flush().ok();
                            }
                        }
                    }
                }
                "device" => {
                    if let Some(p) = params {
                        let kind = p.get("kind").and_then(|s| s.as_str()).unwrap_or("?");
                        let detail = p.get("detail").and_then(|s| s.as_str()).unwrap_or("");
                        let _ = stdout.flush();
                        if detail.is_empty() {
                            eprintln!("\n[device {kind}]");
                        } else {
                            eprintln!("\n[device {kind}: {detail}]");
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub async fn sync_until_idle<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    session_id: &str,
    idle_ms: u32,
    timeout_ms: u32,
) -> Result<String, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let started = std::time::Instant::now();
    let timeout_total = Duration::from_millis(timeout_ms as u64);
    let idle = Duration::from_millis(idle_ms as u64);

    let mut accumulated: Vec<u8> = Vec::new();
    let mut last_growth = std::time::Instant::now();

    // Use short expects to gather chunks and decide when idle.
    loop {
        if started.elapsed() >= timeout_total {
            break;
        }
        let remain = timeout_total.saturating_sub(started.elapsed());
        let step = idle.min(remain);
        // expect ".+" from the current cursor — a failure means nothing arrived in this window.
        let p = ExpectParams {
            session_id: session_id.to_string(),
            pattern: "(?s).+".into(),
            regex: true,
            timeout_ms: Some(step.as_millis() as u32),
            strip_ansi: false,
            strip_echo: None,
            from_seq: None,
            max_bytes: None,
            max_output_bytes: None,
        };
        match call(framed, next_id, "expect", serde_json::to_value(p).unwrap()).await {
            Ok(v) => {
                if let Some(b64) = v.get("before").and_then(|s| s.as_str()) {
                    let mut chunk = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    accumulated.append(&mut chunk);
                }
                if let Some(m) = v.get("match").and_then(|s| s.as_str()) {
                    accumulated.extend_from_slice(m.as_bytes());
                }
                last_growth = std::time::Instant::now();
            }
            Err(CliError::Timeout(_)) => {
                if last_growth.elapsed() >= idle && !accumulated.is_empty() {
                    break;
                }
                // Nothing yet — keep waiting.
            }
            Err(e) => return Err(e),
        }
    }

    // The last non-empty line is the prompt candidate.
    let s = String::from_utf8_lossy(&accumulated);
    let last = s
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or("")
        .to_string();
    Ok(last)
}
