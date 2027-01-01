//! Turning RPC results into terminal or JSON output.

use std::io::IsTerminal;

use base64::Engine as _;
use serde_json::{json, Value};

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
