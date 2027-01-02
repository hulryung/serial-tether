//! Turning RPC results into terminal or JSON output.

use std::io::IsTerminal;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::history::{parse_record, EVENT, INPUT};
use crate::reset::esp32_line_hint;

pub fn print_json_or_pairs(v: &Value, force_json: bool) {
    if force_json {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        return;
    }
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            println!("{k}: {}", val_compact(val));
        }
    } else {
        println!("{}", v);
    }
}

/// Result of `log`: the last `lines` lines of `before`.
pub fn print_log(v: &Value, lines: Option<usize>, missed: bool, force_json: bool) {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(v["before"].as_str().unwrap_or(""))
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let out = last_lines(&text, lines.unwrap_or(usize::MAX));
    if force_json {
        let v = json!({
            "output": out,
            "end_seq": v["end_seq"],
            "truncated": missed || v["truncated"] == json!(true) || out.len() < text.len(),
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    print!("{out}");
    if !out.is_empty() && !out.ends_with('\n') {
        println!();
    }
}

/// Result of `log --since ...`: lines of the log file. `limit` is how many
/// were asked for, if that was limited.
pub fn print_history(text: &str, truncated: bool, limit: Option<usize>, log_dir: &str, force_json: bool) {
    if force_json {
        let entries: Vec<Value> = text
            .lines()
            .filter_map(|line| {
                let (_, kind, text) = parse_record(line)?;
                let mut v = json!({"time": line.split(' ').next()});
                let (name, text) = match kind {
                    INPUT => {
                        let (from, text) = text.strip_prefix('[')?.split_once(']')?;
                        v["from"] = json!(from);
                        ("input", text.strip_prefix(' ').unwrap_or(text))
                    }
                    EVENT => ("event", text),
                    _ => ("output", text),
                };
                v["kind"] = json!(name);
                v["text"] = json!(text);
                Some(v)
            })
            .collect();
        let v = json!({"entries": entries, "truncated": truncated, "log_dir": log_dir});
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return;
    }
    print!("{text}");
    if truncated && limit.is_none_or(|n| text.lines().count() < n) {
        eprintln!(
            "tether: older lines match too. Narrow it with --until or --grep, raise \
             --max-output-bytes, or read the files in {log_dir}"
        );
    } else if text.is_empty() {
        eprintln!("tether: nothing in the log matches");
    }
}

fn last_lines(text: &str, n: usize) -> &str {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let start = match n.checked_sub(1) {
        None => text.len(),
        Some(skip) => body.rmatch_indices('\n').nth(skip).map_or(0, |(i, _)| i + 1),
    };
    &text[start..]
}

/// `status` for people: one block per device. With `-d`, only that device.
pub fn print_status(v: &Value, only: Option<&str>, force_json: bool) {
    let Some(rows) = v["devices"].as_array().filter(|_| !force_json) else {
        print_json_or_pairs(v, force_json);
        return;
    };
    let text = |v: &Value| v.as_str().unwrap_or("?").to_string();
    let mut rows: Vec<&Value> =
        rows.iter().filter(|r| only.is_none_or(|d| r["id"] == d)).collect();
    rows.sort_by_key(|r| (r["id"] != v["default_device"], text(&r["id"])));
    for (i, row) in rows.into_iter().enumerate() {
        if i > 0 {
            println!();
        }
        let d = &row["device"];
        let state = match (d["connected"] == json!(true), row["explicitly_disconnected"] == json!(true)) {
            (_, true) => "released (`tether connect` takes it back)",
            (true, _) => "connected",
            _ => "disconnected",
        };
        println!("device:   {}  ({state})", text(&row["id"]));
        println!("port:     {}  {} baud  {}", text(&d["path"]), d["baud"], framing(d));
        println!("console:  {}", console(d));
        let sessions = row["sessions"].as_array().cloned().unwrap_or_default();
        let name = |s: &Value| s["label"].as_str().unwrap_or("unnamed client").to_string();
        let holder = &row["lock"]["holder_session_id"];
        if !holder.is_null() {
            let who = sessions.iter().find(|s| &s["id"] == holder).map(name);
            println!("in use:   by {}", who.unwrap_or_else(|| "a client".into()));
        }
        let names: Vec<String> = sessions.iter().map(name).collect();
        let names = if names.is_empty() { "none".into() } else { names.join(", ") };
        println!("clients:  {names}");
        println!("log:      {}", row["log_dir"].as_str().unwrap_or("no file"));
    }
}

/// `8N1 flow=none`
fn framing(d: &Value) -> String {
    let parity = d["parity"].as_str().and_then(|p| p.chars().next()).unwrap_or('?');
    format!(
        "{}{}{} flow={}",
        d["data_bits"],
        parity.to_ascii_uppercase(),
        d["stop_bits"],
        d["flow_control"].as_str().unwrap_or("none")
    )
}

fn console(d: &Value) -> String {
    let mut s = match (d["detected_shell"].as_str(), d["shell"].as_str()) {
        (Some(found), _) => format!("{found} (recognised)"),
        (None, shell) => shell.unwrap_or("posix").to_string(),
    };
    for (key, label) in [("prompt", "prompt"), ("detected_prompt", "prompt"), ("newline", "newline")] {
        if let Some(x) = d[key].as_str() {
            s.push_str(&format!(", {label} {x:?}"));
        }
    }
    s
}

pub fn print_match_result(v: &Value, force_json: bool) {
    if force_json {
        // Add a decoded `output` field so an LLM can use it directly.
        let mut out = v.clone();
        if let Some(obj) = out.as_object_mut() {
            if let Some(b64) = obj.get("before").and_then(|s| s.as_str()) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    obj.insert("output".into(), json!(text));
                }
            }
        }
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return;
    }
    // Human-friendly: response text to stdout, metadata to stderr.
    let before_b64 = v.get("before").and_then(|s| s.as_str()).unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(before_b64)
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
    let truncated = v.get("truncated").and_then(|b| b.as_bool()).unwrap_or(false);
    if truncated || std::io::stderr().is_terminal() {
        let m = v.get("match").and_then(|s| s.as_str()).unwrap_or("");
        let dur = v.get("duration_ms").and_then(|n| n.as_u64());
        let mut summary = format!("[matched: {m:?}");
        if let Some(d) = dur {
            summary.push_str(&format!(", {d}ms"));
        }
        if truncated {
            if let Some(orig) = v.get("original_bytes").and_then(|n| n.as_u64()) {
                summary.push_str(&format!(", truncated from {orig}B"));
            } else {
                summary.push_str(", truncated");
            }
        }
        summary.push(']');
        eprintln!("{summary}");
    }
}

pub fn print_ports(v: &Value, force_json: bool) {
    if force_json {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        return;
    }
    let empty = Vec::<Value>::new();
    let ports = v.get("ports").and_then(|p| p.as_array()).unwrap_or(&empty);
    if ports.is_empty() {
        eprintln!("(no ports detected)");
        return;
    }
    for port in ports {
        let path = port.get("path").and_then(|s| s.as_str()).unwrap_or("?");
        let kind = port.get("kind").and_then(|s| s.as_str()).unwrap_or("unknown");
        let mut details: Vec<String> = Vec::new();
        if let Some(s) = port.get("manufacturer").and_then(|s| s.as_str()) {
            details.push(format!("manufacturer={s}"));
        }
        if let Some(s) = port.get("product").and_then(|s| s.as_str()) {
            details.push(format!("product={s}"));
        }
        if let Some(s) = port.get("serial_number").and_then(|s| s.as_str()) {
            details.push(format!("serial={s}"));
        }
        if let (Some(vid), Some(pid)) = (
            port.get("vid").and_then(|s| s.as_str()),
            port.get("pid").and_then(|s| s.as_str()),
        ) {
            details.push(format!("usb={vid}:{pid}"));
        }
        if details.is_empty() {
            println!("{path}  ({kind})");
        } else {
            println!("{path}  ({kind})  {}", details.join(", "));
        }
    }
}

pub fn print_device_list(v: &Value, force_json: bool) {
    if force_json {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        return;
    }
    let empty = Vec::<Value>::new();
    let devices = v.get("devices").and_then(|x| x.as_array()).unwrap_or(&empty);
    let default_id = v.get("default_device").and_then(|s| s.as_str()).unwrap_or("");
    if devices.is_empty() {
        eprintln!("(no devices)");
        return;
    }
    for d in devices {
        let id = d.get("id").and_then(|s| s.as_str()).unwrap_or("?");
        let path = d.get("path").and_then(|s| s.as_str()).unwrap_or("?");
        let baud = d.get("baud").and_then(|n| n.as_u64()).unwrap_or(0);
        let connected = d.get("connected").and_then(|b| b.as_bool()).unwrap_or(false);
        let exp_disc = d
            .get("explicitly_disconnected")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);
        let parity = d.get("parity").and_then(|s| s.as_str()).unwrap_or("none");
        let data_bits = d.get("data_bits").and_then(|n| n.as_u64()).unwrap_or(8);
        let stop_bits = d.get("stop_bits").and_then(|n| n.as_u64()).unwrap_or(1);
        let flow = d.get("flow_control").and_then(|s| s.as_str()).unwrap_or("none");
        let parity_letter = parity.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('?');
        let marker = if id == default_id { " (default)" } else { "" };
        let status = if exp_disc {
            "disconnected (explicit)"
        } else if connected {
            "connected"
        } else {
            "disconnected"
        };
        // Only surface a shell tag when it's not the plain-POSIX default, to
        // keep the common case uncluttered.
        let shell = d.get("shell").and_then(|s| s.as_str()).unwrap_or("posix");
        let shell_tag = if shell != "posix" {
            format!("  shell={shell}")
        } else {
            String::new()
        };
        println!(
            "{:10}  {} @ {} {}{}{} flow={}  [{}]{}{}",
            id, path, baud, data_bits, parity_letter, stop_bits, flow, status, shell_tag, marker
        );
    }
}

pub fn print_modem_status(v: &Value, force_json: bool) {
    if force_json {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
        return;
    }
    let cts = v.get("cts").and_then(|b| b.as_bool()).unwrap_or(false);
    let dsr = v.get("dsr").and_then(|b| b.as_bool()).unwrap_or(false);
    let ri = v.get("ri").and_then(|b| b.as_bool()).unwrap_or(false);
    let dcd = v.get("dcd").and_then(|b| b.as_bool()).unwrap_or(false);
    let mark = |b| if b { "1" } else { "0" };
    println!(
        "CTS={}  DSR={}  RI={}  DCD={}{}",
        mark(cts), mark(dsr), mark(ri), mark(dcd), output_lines_suffix(v)
    );
    if let (Some(dtr), Some(rts)) = (v["dtr"].as_bool(), v["rts"].as_bool()) {
        if let Some(hint) = esp32_line_hint(dtr, rts) {
            eprintln!("note: {hint}");
        }
    }
}

/// `"  DTR=1  RTS=0"`, or nothing if the daemon is too old to report them.
pub fn output_lines_suffix(v: &Value) -> String {
    match (v["dtr"].as_bool(), v["rts"].as_bool()) {
        (Some(dtr), Some(rts)) => format!("  DTR={}  RTS={}", u8::from(dtr), u8::from(rts)),
        _ => String::new(),
    }
}

pub fn print_device_config(device: &Value, force_json: bool) {
    if force_json {
        println!("{}", serde_json::to_string_pretty(device).unwrap_or_default());
        return;
    }
    let path = device.get("path").and_then(|s| s.as_str()).unwrap_or("?");
    let baud = device.get("baud").and_then(|n| n.as_u64()).unwrap_or(0);
    let data_bits = device.get("data_bits").and_then(|n| n.as_u64()).unwrap_or(8);
    let parity = device.get("parity").and_then(|s| s.as_str()).unwrap_or("none");
    let stop_bits = device.get("stop_bits").and_then(|n| n.as_u64()).unwrap_or(1);
    let flow = device.get("flow_control").and_then(|s| s.as_str()).unwrap_or("none");
    let connected = device.get("connected").and_then(|b| b.as_bool()).unwrap_or(false);
    let parity_letter = parity
        .chars()
        .next()
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('?');
    println!("path:         {path}");
    println!("baud:         {baud}");
    println!("framing:      {data_bits}{parity_letter}{stop_bits}");
    println!("flow_control: {flow}");
    println!("connected:    {connected}");
    // Console personality (present on daemons that support `-D shell=`).
    if let Some(shell) = device.get("shell").and_then(|s| s.as_str()) {
        println!("shell:        {shell}");
    }
    if let Some(prompt) = device.get("prompt").and_then(|s| s.as_str()) {
        println!("prompt:       {prompt}");
    }
    if let Some(newline) = device.get("newline").and_then(|s| s.as_str()) {
        println!("newline:      {newline}");
    }
}

/// Append a line terminator if requested.
pub fn apply_newline(data: String, kind: &str) -> String {
    match kind {
        "lf" => format!("{data}\n"),
        "cr" => format!("{data}\r"),
        "crlf" => format!("{data}\r\n"),
        _ => data, // "none" or unknown
    }
}

pub fn val_compact(v: &Value) -> String {
    if v.is_object() || v.is_array() {
        serde_json::to_string(v).unwrap_or_default()
    } else {
        v.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_lines_counts_an_unfinished_line() {
        assert_eq!(last_lines("a\r\nb\r\nc\r\n", 2), "b\r\nc\r\n");
        assert_eq!(last_lines("a\nb\nnsh> ", 2), "b\nnsh> ");
        assert_eq!(last_lines("a\nb", 9), "a\nb");
        assert_eq!(last_lines("a\nb", 0), "");
        assert_eq!(last_lines("", 3), "");
    }
}
