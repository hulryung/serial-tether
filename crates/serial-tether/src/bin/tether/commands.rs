//! One arm per subcommand, run against a connected daemon.

use std::time::Duration;

use base64::Engine as _;
use futures::StreamExt;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use tether_protocol::{
    ExpectParams, HelloParams, Message, NdjsonCodec, Notification, ReadLogParams, RunParams, SendParams, UntilSpec,
};

use crate::cli::*;
use crate::connect::{interactive_allowed, maybe_pick_device};
use crate::exec::*;
use crate::output::*;
#[cfg(unix)]
use crate::pty::{pty_session, user_name, PtyOptions};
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
                user: Some(user_name()),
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
        let interactive =
            interactive_allowed(cli.no_interactive) && !cli.json && !is_scripted(&cmd);
        if let Some(id) = maybe_pick_device(&mut framed, &mut next_id, interactive).await? {
            eprintln!("tether: using device `{id}`.");
            cli.device_id = Some(id);
        }
    }

    let label = format!("tether {}", command_name(&cmd));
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
            print_status(&v, cli.device_id.as_deref(), cli.json);
        }
        Cmd::Log { from_seq: None, max_output_bytes, ref file, lines } if file.wanted() => {
            let q = file.query()?;
            let p = ReadLogParams {
                device_id: cli.device_id.clone(),
                since: q.since.map(|t| t.to_rfc3339()),
                until: q.until.map(|t| t.to_rfc3339()),
                grep: file.grep.clone(),
                lines: file.line_limit(lines).map(|n| n as u64),
                max_bytes: Some(max_output_bytes),
            };
            let v = call(&mut framed, &mut next_id, "read_log", serde_json::to_value(p).unwrap())
                .await
                .map_err(|e| match is_method_not_found(&e) {
                    true => CliError::Protocol(
                        "this tetherd is too old to keep a log file; restart it after upgrading".into(),
                    ),
                    false => e,
                })?;
            print_history(
                v["text"].as_str().unwrap_or(""),
                v["truncated"] == json!(true),
                file.line_limit(lines),
                v["log_dir"].as_str().unwrap_or(""),
                cli.json,
            );
        }
        Cmd::Log { lines, from_seq, max_output_bytes, .. } => {
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "ro", &label).await?;
            let row = device_row(&mut framed, &mut next_id, cli.device_id.as_deref()).await;
            let oldest = row["buffer"]["tail_seq"].as_u64().unwrap_or(0);
            let newest = row["buffer"]["head_seq"].as_u64().unwrap_or(0);
            // A position past the end is from before the daemon restarted.
            let start = from_seq.filter(|s| (oldest..=newest).contains(s)).unwrap_or(oldest);
            // `\z` matches right away, at the end of what is buffered.
            let p = ExpectParams {
                session_id,
                pattern: r"\z".into(),
                regex: true,
                timeout_ms: Some(1000),
                strip_ansi: true,
                strip_echo: None,
                from_seq: Some(start),
                max_bytes: Some(u64::MAX),
                // The reply has to fit in one 1 MiB line, in base64.
                max_output_bytes: Some(max_output_bytes.min(512 * 1024)),
            };
            let v = call(&mut framed, &mut next_id, "expect", serde_json::to_value(p).unwrap()).await?;
            let missed = from_seq.is_some_and(|s| s != start);
            let lines = lines.or(if from_seq.is_none() { Some(100) } else { None });
            print_log(&v, lines, missed, cli.json);
        }
        Cmd::Send { data, base64: is_b64, newline } => {
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", &label).await?;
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
                cli.device_id.as_deref(),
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
            from_seq,
        } => {
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "ro", &label).await?;
            let p = ExpectParams {
                session_id,
                pattern: pattern.clone(),
                regex: !literal,
                timeout_ms: Some(timeout_ms),
                strip_ansi,
                strip_echo: None,
                from_seq,
                max_bytes: None,
                max_output_bytes: Some(max_output_bytes),
            };
            match call_or_retry(
                &mut framed,
                &mut next_id,
                "expect",
                serde_json::to_value(p).unwrap(),
                cli.auto_reconnect,
                cli.device_id.as_deref(),
            )
            .await
            {
                Ok(v) => print_match_result(&v, cli.json),
                Err(CliError::Timeout { partial, .. }) => {
                    return Err(CliError::Timeout {
                        partial,
                        message: format!("timeout after {timeout_ms}ms waiting for {pattern:?}"),
                    });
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
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", &label).await?;
            // Without `-u` this is a command at a prompt, so both the prompt
            // and the line terminator follow from the console. With it, the
            // data may be anything (one key for a boot menu, say) and goes out
            // as given.
            let at_prompt = until.is_none();
            let personality = if at_prompt {
                fetch_personality(&mut framed, &mut next_id, cli.device_id.as_deref(), &session_id).await
            } else {
                Personality::from_row(&device_row(&mut framed, &mut next_id, cli.device_id.as_deref()).await["device"])
            };
            let (until, literal) = match until {
                Some(u) => (u, literal),
                None => match personality.prompt_regex() {
                    Some(re) => (re, false),
                    None => {
                        let dflag = dflag_fragment(cli.device_id.as_deref());
                        return Err(CliError::Usage(format!(
                            "run needs a --until/-u pattern: the device has no `prompt=` \
                             configured and is not sitting at a prompt tether recognises.\n  \
                             e.g. tether{dflag} run \"{data}\" -u \"<prompt-regex>\" --newline cr"
                        )));
                    }
                },
            };
            let terminated = data.ends_with(['\r', '\n']);
            let newline = match newline.or(personality.newline) {
                Some(n) => n,
                None if at_prompt && !terminated => "cr".into(),
                None => "none".into(),
            };
            let unsent = newline == "none" && !terminated;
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
                cli.device_id.as_deref(),
            )
            .await
            {
                Ok(v) => print_match_result(&v, cli.json),
                Err(CliError::Timeout { partial, .. }) => {
                    let mut message = format!("timeout after {timeout_ms}ms waiting for {until:?}");
                    if unsent {
                        message.push_str(
                            ". No line ending was sent, so a command is still waiting for Enter: \
                             add --newline cr",
                        );
                    }
                    return Err(CliError::Timeout { partial, message });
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
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", &label).await?;
            let personality =
                fetch_personality(&mut framed, &mut next_id, cli.device_id.as_deref(), &session_id).await;
            let dflag = dflag_fragment(cli.device_id.as_deref());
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
            let Ok(framing) = Framing::choose(&data, &personality, &newline) else {
                return Err(CliError::Usage(format!(
                    "the device is configured `shell=none` without a `prompt=`, so `exec` can't \
                     tell where the output ends.\n  \
                     Add `prompt=` to the device, or use: \
                     tether{dflag} run \"{data}\" -u \"<prompt-regex>\" --newline cr"
                )));
            };
            let p = RunParams {
                session_id,
                data: None,
                data_text: Some(apply_newline(framing.send.clone(), &newline)),
                until: UntilSpec {
                    pattern: framing.until.clone(),
                    regex: true,
                    strip_ansi,
                },
                timeout_ms: Some(timeout_ms),
                preempt,
                // With markers, the output is cut out on this side: the daemon's
                // first-line echo stripping breaks on wrapped command lines.
                strip_echo: framing.kind == FramingKind::Prompt,
                max_bytes: None,
                max_output_bytes: Some(max_output_bytes),
            };
            match call_or_retry(
                &mut framed,
                &mut next_id,
                "run",
                serde_json::to_value(p).unwrap(),
                cli.auto_reconnect,
                cli.device_id.as_deref(),
            )
            .await
            {
                // Mirror the device command's status, ssh-style.
                Ok(v) => {
                    return match framing.print_result(v, cli.json) {
                        Some(0) => Ok(()),
                        Some(code) => Err(CliError::RemoteExit(code)),
                        None => Err(CliError::UnknownExecStatus),
                    };
                }
                Err(CliError::Timeout { mut partial, .. }) => {
                    let message = exec_timeout_hint(
                        timeout_ms,
                        &partial.output,
                        &framing,
                        &personality,
                        &dflag,
                        &data,
                    );
                    partial.output = framing.partial_output(&partial.output);
                    return Err(CliError::Timeout { partial, message });
                }
                Err(e) => return Err(e),
            }
        }
        Cmd::Tail { from } => {
            let session_id = attach(&mut framed, &mut next_id, &from, cli.device_id.as_deref(), "rw", &label).await?;
            tail_loop(&mut framed, &session_id).await?;
        }
        Cmd::Shell { from } => {
            let session_id = attach(&mut framed, &mut next_id, &from, cli.device_id.as_deref(), "rw", &label).await?;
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
                    return Err(CliError::DeviceDisconnected("device is still disconnected".into()));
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
                    return Err(CliError::Usage(
                        "reset: say how — --esp32-run (reboot), --esp32 or --esp32-usb \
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
            let personality = Personality::from_row(
                &device_row(&mut framed, &mut next_id, cli.device_id.as_deref()).await["device"],
            );
            let nudge = apply_newline(String::new(), personality.newline.as_deref().unwrap_or("cr"));
            let session_id = attach(&mut framed, &mut next_id, "now", cli.device_id.as_deref(), "rw", &label).await?;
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
            strip_ansi: true,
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
            Err(CliError::Timeout { .. }) => {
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
