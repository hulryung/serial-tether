//! Client side of the JSON-RPC calls, and the errors they turn into.

use std::time::Duration;

use base64::Engine as _;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use tether_protocol::message::{ResponsePayload, RpcId};
use tether_protocol::{AttachParams, Message, NdjsonCodec, Request, Response};

#[derive(Debug)]
pub enum CliError {
    /// A `run`/`expect` RPC timed out. Carries the daemon's decoded pre-match
    /// buffer when available (from the error `data.buffered` field), so `exec`
    /// can diagnose *why* the end marker never parsed instead of blaming a
    /// missing prompt.
    Timeout(Option<String>),
    /// `exec` only: the device command ran but returned a non-zero status,
    /// which `tether exec` mirrors as its own exit code (ssh-style).
    RemoteExit(u8),
    /// `exec` only: the command ran and its output was captured, but the
    /// device shell didn't report a numeric status (non-POSIX console left
    /// the `$?` token literal). Distinct from a device failure.
    UnknownExecStatus,
    DeviceDisconnected,
    BufferOverflow,
    LockContention,
    Unauthorized(String),
    Protocol(String),
    Connection(String),
}

impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        CliError::Connection(e.to_string())
    }
}

/// Console personality of a device as reported by the daemon (`-D shell=`,
/// `prompt=`, `newline=`). Drives how `exec` frames commands / picks a line
/// terminator and what `run` uses as its default `-u`.
#[derive(Debug, Clone)]
pub struct Personality {
    /// "posix" | "uboot" | "nsh" | "none".
    pub shell: String,
    /// Default `-u` prompt regex for `run`, if configured.
    pub prompt: Option<String>,
    /// Default line terminator ("lf" | "cr" | "crlf" | "none"), if configured.
    pub newline: Option<String>,
}

impl Personality {
    fn posix() -> Self {
        Self { shell: "posix".into(), prompt: None, newline: None }
    }
}

/// Best-effort lookup of a device's console personality via `list_devices`.
/// Any failure (pre-personality daemon, transport hiccup, device not found)
/// falls back to the POSIX default so behaviour is unchanged in those cases.
pub async fn fetch_personality<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    device_id: Option<&str>,
) -> Personality
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let v = match call(framed, next_id, "list_devices", json!({})).await {
        Ok(v) => v,
        Err(_) => return Personality::posix(),
    };
    let devices = v
        .get("devices")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    let default_id = v.get("default_device").and_then(|s| s.as_str());
    // Mirror the daemon's device resolution: explicit id, else the only
    // device, else the daemon's default. If we can't pin one down, POSIX.
    let entry = match device_id {
        Some(want) => devices
            .iter()
            .find(|d| d.get("id").and_then(|s| s.as_str()) == Some(want)),
        None if devices.len() == 1 => devices.first(),
        None => devices
            .iter()
            .find(|d| d.get("id").and_then(|s| s.as_str()) == default_id),
    };
    match entry {
        Some(d) => Personality {
            shell: d
                .get("shell")
                .and_then(|s| s.as_str())
                .unwrap_or("posix")
                .to_string(),
            prompt: d.get("prompt").and_then(|s| s.as_str()).map(String::from),
            newline: d.get("newline").and_then(|s| s.as_str()).map(String::from),
        },
        None => Personality::posix(),
    }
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
    let req = Request::new(RpcId::Number(id), method, params);
    framed
        .send(Message::Request(req))
        .await
        .map_err(|e| CliError::Connection(e.to_string()))?;
    loop {
        let msg = match tokio::time::timeout(Duration::from_secs(120), framed.next()).await {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => return Err(CliError::Protocol(format!("codec: {e}"))),
            Ok(None) => return Err(CliError::Connection("daemon closed connection".into())),
            Err(_) => return Err(CliError::Connection(format!("rpc timeout for {method}"))),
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
) -> Result<Value, CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let first = call(framed, next_id, method, params.clone()).await;
    if !auto_reconnect || method == "reconnect" {
        return first;
    }
    if !matches!(&first, Err(CliError::DeviceDisconnected)) {
        return first;
    }
    eprintln!("tether: device disconnected — attempting reconnect …");
    let recon = call(
        framed,
        next_id,
        "reconnect",
        json!({"wait": true, "timeout_ms": 10000}),
    )
    .await;
    match recon {
        Ok(v) if v.get("device_connected").and_then(|b| b.as_bool()).unwrap_or(false) => {
            eprintln!("tether: reconnected — retrying {method}");
            call(framed, next_id, method, params).await
        }
        Ok(_) => {
            eprintln!("tether: reconnect did not bring device back; failing");
            Err(CliError::DeviceDisconnected)
        }
        Err(e) => {
            eprintln!("tether: reconnect call failed: {e:?}");
            first
        }
    }
}

pub fn map_rpc_error(code: i32, msg: String, data: Option<Value>) -> CliError {
    use tether_protocol::error::ErrorCode as E;
    if code == E::Timeout.as_i32() {
        // Preserve the daemon's pre-match buffer (base64 in `data.buffered`)
        // so exec can classify the failure. Decode lossily; None if absent.
        let buffered = data
            .as_ref()
            .and_then(|d| d.get("buffered"))
            .and_then(|s| s.as_str())
            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        CliError::Timeout(buffered)
    } else if code == E::DeviceDisconnected.as_i32() {
        CliError::DeviceDisconnected
    } else if code == E::BufferOverflow.as_i32() {
        CliError::BufferOverflow
    } else if code == E::LockContention.as_i32() {
        CliError::LockContention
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
