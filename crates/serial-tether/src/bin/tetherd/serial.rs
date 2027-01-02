//! Serial-device abstraction with auto-reconnect.
//!
//! A single owner task wraps an "outer" reconnect loop around the per-session
//! IO loop. On any disconnect (EOF, error, or an explicit `force_reconnect`
//! signal) the task closes the device, fails any in-flight writes, then sleeps
//! a short backoff and tries to reopen. The outer loop runs forever.
//!
//! Two backends:
//! - `Real`: tokio-serial. Real serial ports that accept termios setup.
//! - `Fd`: a plain fd wrapped with `O_NONBLOCK` + `AsyncFd`. Used for PTYs,
//!   socat pairs, and other non-strict-termios devices. `tokio::fs::File` is
//!   cancel-unsafe on PTYs, so we don't use it.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use parking_lot::Mutex;
use tokio::io::{unix::AsyncFd, AsyncRead as _, AsyncWrite as _, Interest, ReadBuf};
use tokio::sync::{broadcast, mpsc, Notify};

use tether_protocol::LineStep;

use crate::buffer::RingBuffer;
use crate::ports::{self, Target, UsbId, UsbPort};
use crate::state::{DeviceEvent, DeviceEventKind, DeviceState};

/// The boards of this daemon: for each its USB identity, if it has one, and the
/// port it has open.
#[derive(Default)]
pub struct Boards(Mutex<HashMap<String, Board>>);
type Board = (Option<UsbId>, Option<String>);

/// Finds the port of one board before every open, since a replugged USB adapter
/// can come back under another name.
pub struct Locator {
    id: String,
    target: Target,
    boards: Arc<Boards>,
    /// `ports::usb_ports`, except in tests.
    list: fn() -> Vec<UsbPort>,
}

impl Locator {
    pub fn new(id: &str, target: Target, boards: Arc<Boards>, list: fn() -> Vec<UsbPort>) -> Self {
        let l = Self { id: id.to_string(), target, boards, list };
        l.publish(None);
        l
    }

    fn publish(&self, open: Option<String>) {
        self.boards.0.lock().insert(self.id.clone(), (self.target.usb.clone(), open));
    }

    /// The path to open now.
    pub fn find(&self) -> Result<String> {
        if self.target.usb.is_none() {
            return Ok(self.target.path.clone());
        }
        let others: Vec<_> = {
            let boards = self.boards.0.lock();
            boards.iter().filter(|(id, _)| **id != self.id).map(|(_, b)| b.clone()).collect()
        };
        ports::locate(&self.target, &(self.list)(), &others).map_err(anyhow::Error::msg)
    }

    fn opened(&mut self, path: &str) {
        if !self.target.pinned {
            let usb = ports::usb_id_of(path, &(self.list)());
            if let (Some(was), Some(now)) = (&self.target.usb, &usb) {
                if !was.matches(now) {
                    tracing::warn!(path, %was, %now, "a different USB device is on this port now");
                }
            }
            self.target.usb = usb;
        }
        self.publish(Some(path.to_string()));
    }

    fn closed(&self) {
        self.publish(None);
    }
}

#[derive(Debug, Clone)]
pub struct SerialConfig {
    /// Where the board is now, or was last.
    pub path: String,
    pub baud: u32,
    pub data_bits: DataBits,
    pub parity: Parity,
    pub stop_bits: StopBits,
    pub flow_control: FlowControl,
}

/// Mirror of tokio_serial / serialport enums, but as our own type so the
/// protocol crate stays decoupled from serialport-rs version churn and we
/// can serialise to/from JSON-friendly strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataBits { Five, Six, Seven, Eight }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parity { None, Odd, Even }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopBits { One, Two }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowControl { None, Software, Hardware }

impl DataBits {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self { Self::Five => "5", Self::Six => "6", Self::Seven => "7", Self::Eight => "8" }
    }
    pub fn as_u8(self) -> u8 {
        match self { Self::Five => 5, Self::Six => 6, Self::Seven => 7, Self::Eight => 8 }
    }
    pub fn from_u8(n: u8) -> Option<Self> {
        match n { 5 => Some(Self::Five), 6 => Some(Self::Six), 7 => Some(Self::Seven), 8 => Some(Self::Eight), _ => None }
    }
    pub fn to_serial(self) -> tokio_serial::DataBits {
        match self {
            Self::Five => tokio_serial::DataBits::Five,
            Self::Six => tokio_serial::DataBits::Six,
            Self::Seven => tokio_serial::DataBits::Seven,
            Self::Eight => tokio_serial::DataBits::Eight,
        }
    }
}

impl Parity {
    pub fn as_str(self) -> &'static str {
        match self { Self::None => "none", Self::Odd => "odd", Self::Even => "even" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" | "n" => Some(Self::None),
            "odd" | "o" => Some(Self::Odd),
            "even" | "e" => Some(Self::Even),
            _ => None,
        }
    }
    pub fn to_serial(self) -> tokio_serial::Parity {
        match self {
            Self::None => tokio_serial::Parity::None,
            Self::Odd => tokio_serial::Parity::Odd,
            Self::Even => tokio_serial::Parity::Even,
        }
    }
}

impl StopBits {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self { Self::One => "1", Self::Two => "2" }
    }
    pub fn as_u8(self) -> u8 {
        match self { Self::One => 1, Self::Two => 2 }
    }
    pub fn from_u8(n: u8) -> Option<Self> {
        match n { 1 => Some(Self::One), 2 => Some(Self::Two), _ => None }
    }
    pub fn to_serial(self) -> tokio_serial::StopBits {
        match self {
            Self::One => tokio_serial::StopBits::One,
            Self::Two => tokio_serial::StopBits::Two,
        }
    }
}

impl FlowControl {
    pub fn as_str(self) -> &'static str {
        match self { Self::None => "none", Self::Software => "software", Self::Hardware => "hardware" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "none" | "off" => Some(Self::None),
            "software" | "soft" | "xon" | "xon/xoff" => Some(Self::Software),
            "hardware" | "hard" | "rts/cts" | "rtscts" => Some(Self::Hardware),
            _ => None,
        }
    }
    pub fn to_serial(self) -> tokio_serial::FlowControl {
        match self {
            Self::None => tokio_serial::FlowControl::None,
            Self::Software => tokio_serial::FlowControl::Software,
            Self::Hardware => tokio_serial::FlowControl::Hardware,
        }
    }
}

/// Snapshot of the four input modem status lines. Filled by
/// `read_modem_status`. Returns Ok on the Real backend (tokio_serial), Err
/// (Unsupported) on the Fd backend.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModemStatus {
    pub cts: bool,
    pub dsr: bool,
    pub ri: bool,
    pub dcd: bool,
    /// Output lines, as currently driven.
    pub dtr: bool,
    pub rts: bool,
}

/// Control commands sent into the serial owner task.
pub enum ControlMsg {
    /// Apply a partial settings update via `set_device`.
    Apply {
        baud: Option<u32>,
        data_bits: Option<DataBits>,
        parity: Option<Parity>,
        stop_bits: Option<StopBits>,
        flow_control: Option<FlowControl>,
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
    /// Pulse a serial break for the given duration. tio's default is 250ms.
    SendBreak {
        duration_ms: u32,
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
    /// Drive the DTR (Data Terminal Ready) output line.
    SetDtr {
        on: bool,
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
    /// Drive the RTS (Request To Send) output line.
    SetRts {
        on: bool,
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
    /// Run a DTR/RTS sequence without letting anything else in between.
    DriveLines {
        steps: Vec<LineStep>,
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
    /// Read the modem status lines, inputs and outputs.
    ReadModem {
        ack: tokio::sync::oneshot::Sender<Result<ModemStatus, std::io::Error>>,
    },
    /// Explicitly close the device. The owner task drops the open port and
    /// stops auto-reconnecting until `Connect` arrives. Used by
    /// `disconnect_device`.
    Disconnect {
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
    /// Lift the explicit-disconnect flag and force an immediate reopen.
    /// Used by `connect_device`.
    Connect {
        ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    },
}

#[derive(Clone)]
pub struct SerialControl {
    tx: mpsc::Sender<ControlMsg>,
}

/// Helper: send a ControlMsg variant and await the ack. Centralises the
/// "channel closed" / "ack dropped" wiring so each public method stays
/// short.
async fn ctrl_send_unit(
    tx: &mpsc::Sender<ControlMsg>,
    build: impl FnOnce(tokio::sync::oneshot::Sender<Result<(), std::io::Error>>) -> ControlMsg,
) -> Result<(), std::io::Error> {
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    if tx.send(build(ack_tx)).await.is_err() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "serial task gone",
        ));
    }
    ack_rx.await.map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "serial task dropped")
    })?
}

impl SerialControl {
    pub async fn apply(
        &self,
        baud: Option<u32>,
        data_bits: Option<DataBits>,
        parity: Option<Parity>,
        stop_bits: Option<StopBits>,
        flow_control: Option<FlowControl>,
    ) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::Apply {
            baud,
            data_bits,
            parity,
            stop_bits,
            flow_control,
            ack,
        })
        .await
    }

    pub async fn send_break(&self, duration_ms: u32) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::SendBreak { duration_ms, ack }).await
    }

    pub async fn set_dtr(&self, on: bool) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::SetDtr { on, ack }).await
    }

    pub async fn set_rts(&self, on: bool) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::SetRts { on, ack }).await
    }

    pub async fn drive_lines(&self, steps: Vec<LineStep>) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::DriveLines { steps, ack }).await
    }

    pub async fn read_modem(&self) -> Result<ModemStatus, std::io::Error> {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        if self.tx.send(ControlMsg::ReadModem { ack: ack_tx }).await.is_err() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "serial task gone",
            ));
        }
        ack_rx.await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "serial task dropped")
        })?
    }

    pub async fn disconnect(&self) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::Disconnect { ack }).await
    }

    pub async fn connect(&self) -> Result<(), std::io::Error> {
        ctrl_send_unit(&self.tx, |ack| ControlMsg::Connect { ack }).await
    }
}

pub enum SerialPort {
    Real(tokio_serial::SerialStream),
    Fd(FdPort),
}

pub struct FdPort {
    fd: AsyncFd<OwnedFd>,
}

impl FdPort {
    fn open(path: &str) -> Result<Self> {
        use std::ffi::CString;
        let cpath = CString::new(path).context("path has NUL")?;
        let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK;
        // SAFETY: open(2) is FFI; we check the result before use.
        let raw: RawFd = unsafe { libc::open(cpath.as_ptr(), flags) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| format!("open {path}"));
        }
        // SAFETY: raw was just produced by open(2) and is owned by this process.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let fd = AsyncFd::with_interest(owned, Interest::READABLE | Interest::WRITABLE)?;
        Ok(Self { fd })
    }

    fn poll_read(&self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        loop {
            let mut guard = ready!(self.fd.poll_read_ready(cx))?;
            let res = guard.try_io(|fd| {
                // SAFETY: raw fd is valid; buf is a writable slice.
                let n = unsafe {
                    libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len())
                };
                usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
            });
            // `Err` here means "would block": readiness was cleared, poll again.
            if let Ok(res) = res {
                return Poll::Ready(res);
            }
        }
    }

    fn poll_write(&self, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        loop {
            let mut guard = ready!(self.fd.poll_write_ready(cx))?;
            let res = guard.try_io(|fd| {
                // SAFETY: raw fd is valid; data is a readable slice.
                let n = unsafe {
                    libc::write(fd.as_raw_fd(), data.as_ptr() as *const _, data.len())
                };
                usize::try_from(n).map_err(|_| std::io::Error::last_os_error())
            });
            if let Ok(res) = res {
                return Poll::Ready(res);
            }
        }
    }
}

impl SerialPort {
    pub async fn open(cfg: &SerialConfig) -> Result<Self> {
        if !std::path::Path::new(&cfg.path).exists() {
            anyhow::bail!("{} does not exist (not plugged in?)", cfg.path);
        }
        match tokio_serial::SerialStream::open(
            &tokio_serial::new(&cfg.path, cfg.baud).timeout(Duration::from_millis(0)),
        ) {
            Ok(mut s) => {
                // termios-capable backend: apply the full config so a non-default
                // data_bits/parity/stop_bits/flow_control sticks across reconnects.
                use tokio_serial::SerialPort as _;
                if let Err(e) = s.set_data_bits(cfg.data_bits.to_serial()) {
                    tracing::warn!(error=%e, "set_data_bits failed (continuing)");
                }
                if let Err(e) = s.set_parity(cfg.parity.to_serial()) {
                    tracing::warn!(error=%e, "set_parity failed (continuing)");
                }
                if let Err(e) = s.set_stop_bits(cfg.stop_bits.to_serial()) {
                    tracing::warn!(error=%e, "set_stop_bits failed (continuing)");
                }
                if let Err(e) = s.set_flow_control(cfg.flow_control.to_serial()) {
                    tracing::warn!(error=%e, "set_flow_control failed (continuing)");
                }
                Ok(SerialPort::Real(s))
            }
            Err(e) => {
                tracing::debug!(
                    path = %cfg.path, error = %e,
                    "tokio-serial open failed; falling back to AsyncFd"
                );
                Ok(SerialPort::Fd(FdPort::open(&cfg.path)?))
            }
        }
    }
}

/// Handle the daemon uses to write to the serial device.
#[derive(Clone)]
pub struct SerialWriter {
    tx: mpsc::Sender<WriteJob>,
}

struct WriteJob {
    data: Vec<u8>,
    /// Returns the buffer's head_seq immediately before the write so the
    /// caller can pass it to a race-free `expect`.
    ack: tokio::sync::oneshot::Sender<Result<u64, std::io::Error>>,
}

impl SerialWriter {
    pub async fn write(&self, data: Vec<u8>) -> Result<u64, std::io::Error> {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(WriteJob { data, ack: ack_tx })
            .await
            .is_err()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "serial task gone",
            ));
        }
        ack_rx.await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "serial task dropped")
        })?
    }
}

/// Spawn the serial owner task. The task runs forever, reconnecting whenever
/// the device disappears (EOF, error, or `force_reconnect`).
///
/// `cfg` is shared mutable state: the owner task is the authoritative writer
/// (it stores a successful Apply back here so the next reconnect uses the
/// updated settings); other code reads it for `status` / `hello`.
///
/// Returns (writer, control, join_handle).
pub fn spawn(
    mut locator: Locator,
    cfg: Arc<Mutex<SerialConfig>>,
    buffer: RingBuffer,
    state: Arc<Mutex<DeviceState>>,
    force_reconnect: Arc<Notify>,
    reconnected: Arc<Notify>,
    device_events: broadcast::Sender<DeviceEvent>,
) -> (SerialWriter, SerialControl, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<WriteJob>(64);
    let writer = SerialWriter { tx };
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ControlMsg>(8);
    let control = SerialControl { tx: ctrl_tx };

    let handle = tokio::spawn(async move {
        let initial_backoff = Duration::from_millis(500);
        // Also how long a replugged board can go unnoticed.
        let max_backoff = Duration::from_secs(2);
        let mut backoff = initial_backoff;

        loop {
            // If the operator has explicitly disconnected this device
            // (`disconnect_device` RPC), park here. The port is closed and
            // we don't auto-reopen until `connect_device` clears the flag.
            if state.lock().explicitly_disconnected {
                tracing::info!(path = %cfg.lock().path, "device parked (explicitly disconnected)");
                loop {
                    tokio::select! {
                        Some(job) = rx.recv() => {
                            let _ = job.ack.send(Err(std::io::Error::new(
                                std::io::ErrorKind::NotConnected,
                                "device explicitly disconnected",
                            )));
                        }
                        Some(msg) = ctrl_rx.recv() => {
                            match handle_ctrl_closed(msg, &cfg, &state) {
                                CtrlOutcome::Continue => {}
                                CtrlOutcome::ExitSession(_) => {
                                    // `Connect` clears the flag and asks us
                                    // to retry. Apply during park kicks the
                                    // same way (it'll re-park immediately if
                                    // the flag is still set, e.g. another
                                    // Disconnect arrived first).
                                    if !state.lock().explicitly_disconnected {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                // Drop straight into the open loop — backoff resets so the
                // first reconnect attempt happens immediately.
                backoff = initial_backoff;
            }

            // Snapshot the latest config before each open, so a `set_device`
            // applied while we were waiting to reconnect actually takes effect.
            let mut snapshot = cfg.lock().clone();
            // Try to open the device. While in retry, drain pending write
            // jobs immediately with a NotConnected error so clients don't wait.
            let port = loop {
                let opened = match locator.find() {
                    Ok(path) => {
                        snapshot.path = path;
                        SerialPort::open(&snapshot).await
                    }
                    Err(e) => Err(e),
                };
                match opened {
                    Ok(p) => {
                        tracing::info!(path = %snapshot.path, "serial opened");
                        locator.opened(&snapshot.path);
                        let moved = {
                            let mut c = cfg.lock();
                            let moved = c.path != snapshot.path;
                            c.path.clone_from(&snapshot.path);
                            moved
                        };
                        let was_connected = {
                            let mut s = state.lock();
                            let prev = s.connected;
                            s.connected = true;
                            s.last_open_at = Some(Instant::now());
                            s.last_disconnect_reason = None;
                            s.consecutive_open_failures = 0;
                            prev
                        };
                        if !was_connected {
                            // First open or coming back up — clients want to know.
                            let _ = device_events.send(DeviceEvent {
                                kind: DeviceEventKind::Reconnected,
                                detail: moved.then(|| format!("now at {}", snapshot.path)),
                            });
                        }
                        reconnected.notify_waiters();
                        backoff = initial_backoff;
                        break p;
                    }
                    Err(e) => {
                        let reason = format!("{e:#}");
                        {
                            let mut s = state.lock();
                            // Once per reason: a board can stay away for days.
                            if s.last_disconnect_reason.as_ref() != Some(&reason) {
                                tracing::warn!(
                                    path = %snapshot.path, error = %reason,
                                    "serial open failed; will keep trying"
                                );
                            }
                            s.connected = false;
                            s.last_disconnect_reason = Some(reason.clone());
                            s.consecutive_open_failures += 1;
                        }
                        // While waiting, fail any pending writes immediately
                        // and react to a force_reconnect kick. Control messages
                        // mutate the shared config and request a reconnect so
                        // the next open uses the new settings.
                        let sleep = tokio::time::sleep(backoff);
                        tokio::pin!(sleep);
                        loop {
                            tokio::select! {
                                _ = &mut sleep => break,
                                _ = force_reconnect.notified() => break,
                                Some(job) = rx.recv() => {
                                    let _ = job.ack.send(Err(std::io::Error::new(
                                        std::io::ErrorKind::NotConnected,
                                        "device disconnected",
                                    )));
                                }
                                Some(msg) = ctrl_rx.recv() => {
                                    match handle_ctrl_closed(msg, &cfg, &state) {
                                        CtrlOutcome::Continue => {}
                                        // Apply / Connect both kick the outer loop to
                                        // retry the open immediately rather than wait
                                        // out the backoff sleep.
                                        CtrlOutcome::ExitSession(_) => break,
                                    }
                                }
                            }
                        }
                        backoff = (backoff * 2).min(max_backoff);
                        continue;
                    }
                }
            };

            // Run one IO session with the open port. Returns a string reason
            // explaining why we exited (EOF, write error, force, etc.).
            let reason = run_io_session(
                port,
                &buffer,
                &mut rx,
                &mut ctrl_rx,
                &cfg,
                &state,
                &force_reconnect,
            )
            .await;
            locator.closed();
            tracing::warn!(reason = %reason, "serial session ended");
            {
                let mut s = state.lock();
                s.connected = false;
                s.last_disconnect_reason = Some(reason.clone());
                s.disconnect_count += 1;
            }
            let _ = device_events.send(DeviceEvent {
                kind: DeviceEventKind::Disconnected,
                detail: Some(reason),
            });
            // Brief gap before next reopen attempt so a flapping device
            // doesn't pin a CPU.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    (writer, control, handle)
}

/// Apply a (partial) settings update to the live `tokio_serial::SerialStream`.
/// Returns the first error encountered, or Ok if every requested change took.
fn apply_to_real(
    s: &mut tokio_serial::SerialStream,
    baud: Option<u32>,
    data_bits: Option<DataBits>,
    parity: Option<Parity>,
    stop_bits: Option<StopBits>,
    flow_control: Option<FlowControl>,
) -> std::io::Result<()> {
    use tokio_serial::SerialPort as _;
    if let Some(v) = baud {
        s.set_baud_rate(v).map_err(serialport_to_io)?;
    }
    if let Some(v) = data_bits {
        s.set_data_bits(v.to_serial()).map_err(serialport_to_io)?;
    }
    if let Some(v) = parity {
        s.set_parity(v.to_serial()).map_err(serialport_to_io)?;
    }
    if let Some(v) = stop_bits {
        s.set_stop_bits(v.to_serial()).map_err(serialport_to_io)?;
    }
    if let Some(v) = flow_control {
        s.set_flow_control(v.to_serial()).map_err(serialport_to_io)?;
    }
    Ok(())
}

fn serialport_to_io(e: tokio_serial::Error) -> std::io::Error {
    std::io::Error::other(e.to_string())
}

/// Persist a successful Apply into the shared config so the next reopen
/// (if any) uses the new settings.
fn write_apply_to_cfg(
    cfg: &Arc<Mutex<SerialConfig>>,
    baud: Option<u32>,
    data_bits: Option<DataBits>,
    parity: Option<Parity>,
    stop_bits: Option<StopBits>,
    flow_control: Option<FlowControl>,
) {
    let mut c = cfg.lock();
    if let Some(v) = baud { c.baud = v; }
    if let Some(v) = data_bits { c.data_bits = v; }
    if let Some(v) = parity { c.parity = v; }
    if let Some(v) = stop_bits { c.stop_bits = v; }
    if let Some(v) = flow_control { c.flow_control = v; }
}

/// Under hardware flow control the driver raises and drops RTS by itself, so
/// setting it by hand is ignored or undone depending on the driver. Refuse
/// instead of pretending: on boards that reset through RTS the caller would
/// believe a reset happened.
fn check_rts_is_ours(cfg: &Mutex<SerialConfig>) -> std::io::Result<()> {
    if cfg.lock().flow_control == FlowControl::Hardware {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "RTS is driven by hardware flow control on this device; \
             turn that off first (`tether config --flow none`)",
        ));
    }
    Ok(())
}

/// The output lines (`TIOCM_*` bits) as currently driven.
fn line_bits(s: &tokio_serial::SerialStream) -> std::io::Result<libc::c_int> {
    let mut bits: libc::c_int = 0;
    // SAFETY: the fd is open and TIOCMGET writes one int.
    if unsafe { libc::ioctl(s.as_raw_fd(), libc::TIOCMGET, &mut bits) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(bits)
}

/// Set DTR and/or RTS. Given both, they change in a single ioctl: ESP32-style
/// reset circuits act on the combination, so passing through an intermediate
/// one can release the chip from reset with the wrong boot mode.
fn set_lines(
    s: &mut tokio_serial::SerialStream,
    dtr: Option<bool>,
    rts: Option<bool>,
) -> std::io::Result<()> {
    use tokio_serial::SerialPort as _;
    match (dtr, rts) {
        (Some(dtr), Some(rts)) => {
            let mut bits = line_bits(s)? & !(libc::TIOCM_DTR | libc::TIOCM_RTS);
            if dtr {
                bits |= libc::TIOCM_DTR;
            }
            if rts {
                bits |= libc::TIOCM_RTS;
            }
            // SAFETY: the fd is open and TIOCMSET reads one int.
            if unsafe { libc::ioctl(s.as_raw_fd(), libc::TIOCMSET, &bits) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
        (Some(dtr), None) => s.write_data_terminal_ready(dtr).map_err(serialport_to_io),
        (None, Some(rts)) => s.write_request_to_send(rts).map_err(serialport_to_io),
        (None, None) => Ok(()),
    }
}

/// Run a DTR/RTS sequence. Keeps reading meanwhile so the boot log that
/// follows a reset isn't held up. `Err` means the port itself went away and
/// carries the reason to end the session with; the ack is always sent.
async fn drive_lines(
    port: &mut SerialPort,
    steps: Vec<LineStep>,
    ack: tokio::sync::oneshot::Sender<Result<(), std::io::Error>>,
    buffer: &RingBuffer,
    cfg: &Mutex<SerialConfig>,
) -> Result<(), String> {
    if matches!(port, SerialPort::Fd(_)) {
        let _ = ack.send(Err(unsupported()));
        return Ok(());
    }
    if steps.iter().any(|s| s.rts.is_some()) {
        if let Err(e) = check_rts_is_ours(cfg) {
            let _ = ack.send(Err(e));
            return Ok(());
        }
    }
    let mut read_buf = [0u8; 4096];
    for step in steps {
        if let SerialPort::Real(s) = port {
            if let Err(e) = set_lines(s, step.dtr, step.rts) {
                let _ = ack.send(Err(e));
                return Ok(());
            }
        }
        let Some(ms) = step.wait_ms else { continue };
        let sleep = tokio::time::sleep(Duration::from_millis(ms));
        tokio::pin!(sleep);
        loop {
            let ev = tokio::select! {
                biased;
                _ = &mut sleep => break,
                ev = port.next_io(None, &mut read_buf) => ev,
            };
            let reason = match ev {
                IoEvent::Read(Ok(n)) if n > 0 => {
                    buffer.push(&read_buf[..n]);
                    continue;
                }
                IoEvent::Read(Err(e)) => format!("read error: {e}"),
                _ => "EOF".to_string(),
            };
            let _ = ack.send(Err(std::io::Error::other(format!(
                "port went away during the DTR/RTS sequence ({reason}); \
                 boards with native USB can do this when they reset"
            ))));
            return Err(reason);
        }
    }
    let _ = ack.send(Ok(()));
    Ok(())
}

fn unsupported() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "device backend doesn't support this",
    )
}

/// Read the modem status lines from a tokio-serial port.
fn read_modem_real(s: &mut tokio_serial::SerialStream) -> std::io::Result<ModemStatus> {
    use tokio_serial::SerialPort as _;
    let out = line_bits(s)?;
    Ok(ModemStatus {
        cts: s.read_clear_to_send().map_err(serialport_to_io)?,
        dsr: s.read_data_set_ready().map_err(serialport_to_io)?,
        ri: s.read_ring_indicator().map_err(serialport_to_io)?,
        dcd: s.read_carrier_detect().map_err(serialport_to_io)?,
        dtr: out & libc::TIOCM_DTR != 0,
        rts: out & libc::TIOCM_RTS != 0,
    })
}

/// Outcome of dispatching a ControlMsg.
enum CtrlOutcome {
    /// Continue the current loop — handled inline.
    Continue,
    /// Caller should exit `run_io_session` with this reason. Used by
    /// `Disconnect` to release the open port back to the outer loop, which
    /// will then see `state.explicitly_disconnected` and park.
    ExitSession(String),
}

/// Handle one ControlMsg against a live Real port. Hardware operations
/// (break / dtr / rts / modem) work; Apply is committed and persisted.
/// Disconnect sets the `explicitly_disconnected` flag and asks the caller
/// to drop the port. Connect on a connected port is a no-op success.
async fn handle_ctrl_real(
    s: &mut tokio_serial::SerialStream,
    msg: ControlMsg,
    cfg: &Arc<Mutex<SerialConfig>>,
    state: &Arc<Mutex<DeviceState>>,
) -> CtrlOutcome {
    use tokio_serial::SerialPort as _;
    match msg {
        ControlMsg::Apply {
            baud,
            data_bits,
            parity,
            stop_bits,
            flow_control,
            ack,
        } => {
            match apply_to_real(s, baud, data_bits, parity, stop_bits, flow_control) {
                Ok(()) => {
                    write_apply_to_cfg(cfg, baud, data_bits, parity, stop_bits, flow_control);
                    let _ = ack.send(Ok(()));
                }
                Err(e) => {
                    let _ = ack.send(Err(e));
                }
            }
            CtrlOutcome::Continue
        }
        ControlMsg::SendBreak { duration_ms, ack } => {
            // tio's behavior: assert break, sleep, deassert. We do this without
            // releasing the select! because writes/reads against the port while
            // break is asserted are the operator's intent (mostly nothing).
            let res = (|| -> std::io::Result<()> {
                s.set_break().map_err(serialport_to_io)?;
                Ok(())
            })();
            if let Err(e) = res {
                let _ = ack.send(Err(e));
                return CtrlOutcome::Continue;
            }
            tokio::time::sleep(Duration::from_millis(duration_ms as u64)).await;
            let res = s.clear_break().map_err(serialport_to_io);
            let _ = ack.send(res);
            CtrlOutcome::Continue
        }
        ControlMsg::SetDtr { on, ack } => {
            let _ = ack.send(set_lines(s, Some(on), None));
            CtrlOutcome::Continue
        }
        ControlMsg::SetRts { on, ack } => {
            let _ = ack.send(check_rts_is_ours(cfg).and_then(|()| set_lines(s, None, Some(on))));
            CtrlOutcome::Continue
        }
        // `io_loop` runs this one itself.
        ControlMsg::DriveLines { ack, .. } => {
            let _ = ack.send(Err(unsupported()));
            CtrlOutcome::Continue
        }
        ControlMsg::ReadModem { ack } => {
            let _ = ack.send(read_modem_real(s));
            CtrlOutcome::Continue
        }
        ControlMsg::Disconnect { ack } => {
            state.lock().explicitly_disconnected = true;
            let _ = ack.send(Ok(()));
            CtrlOutcome::ExitSession("explicit disconnect".into())
        }
        ControlMsg::Connect { ack } => {
            // Already connected — clearing the flag is defensive.
            state.lock().explicitly_disconnected = false;
            let _ = ack.send(Ok(()));
            CtrlOutcome::Continue
        }
    }
}

/// Same as `handle_ctrl_real` but for the Fd backend (PTYs, pipes, etc.).
/// Hardware control returns `Unsupported`; Apply / Disconnect / Connect
/// behave the same as on Real.
async fn handle_ctrl_fd(
    msg: ControlMsg,
    cfg: &Arc<Mutex<SerialConfig>>,
    state: &Arc<Mutex<DeviceState>>,
) -> CtrlOutcome {
    match msg {
        ControlMsg::Apply {
            baud,
            data_bits,
            parity,
            stop_bits,
            flow_control,
            ack,
        } => {
            // Fd backend can't apply termios, but we still update the shared
            // config so a future re-open against a Real backend would honor
            // it. This matches v0.7 behavior.
            write_apply_to_cfg(cfg, baud, data_bits, parity, stop_bits, flow_control);
            let _ = ack.send(Err(unsupported()));
            CtrlOutcome::Continue
        }
        ControlMsg::SendBreak { ack, .. }
        | ControlMsg::SetDtr { ack, .. }
        | ControlMsg::SetRts { ack, .. }
        | ControlMsg::DriveLines { ack, .. } => {
            let _ = ack.send(Err(unsupported()));
            CtrlOutcome::Continue
        }
        ControlMsg::ReadModem { ack } => {
            let _ = ack.send(Err(unsupported()));
            CtrlOutcome::Continue
        }
        ControlMsg::Disconnect { ack } => {
            state.lock().explicitly_disconnected = true;
            let _ = ack.send(Ok(()));
            CtrlOutcome::ExitSession("explicit disconnect".into())
        }
        ControlMsg::Connect { ack } => {
            state.lock().explicitly_disconnected = false;
            let _ = ack.send(Ok(()));
            CtrlOutcome::Continue
        }
    }
}

/// Handle a ControlMsg while the device is *closed* (between sessions, in
/// the outer reconnect/park loop). Most hardware ops return NotConnected;
/// Apply persists into shared cfg; Disconnect sets the flag (no-op-ish);
/// Connect clears it and signals "kick the outer loop to retry".
fn handle_ctrl_closed(
    msg: ControlMsg,
    cfg: &Arc<Mutex<SerialConfig>>,
    state: &Arc<Mutex<DeviceState>>,
) -> CtrlOutcome {
    let not_connected =
        || std::io::Error::new(std::io::ErrorKind::NotConnected, "device disconnected");
    match msg {
        ControlMsg::Apply {
            baud,
            data_bits,
            parity,
            stop_bits,
            flow_control,
            ack,
        } => {
            // Persist for next reopen, then ask the outer loop to retry now.
            write_apply_to_cfg(cfg, baud, data_bits, parity, stop_bits, flow_control);
            let _ = ack.send(Ok(()));
            CtrlOutcome::ExitSession("apply during disconnect — kick reopen".into())
        }
        ControlMsg::SendBreak { ack, .. }
        | ControlMsg::SetDtr { ack, .. }
        | ControlMsg::SetRts { ack, .. }
        | ControlMsg::DriveLines { ack, .. } => {
            let _ = ack.send(Err(not_connected()));
            CtrlOutcome::Continue
        }
        ControlMsg::ReadModem { ack } => {
            let _ = ack.send(Err(not_connected()));
            CtrlOutcome::Continue
        }
        ControlMsg::Disconnect { ack } => {
            state.lock().explicitly_disconnected = true;
            let _ = ack.send(Ok(()));
            CtrlOutcome::Continue
        }
        ControlMsg::Connect { ack } => {
            state.lock().explicitly_disconnected = false;
            let _ = ack.send(Ok(()));
            // Tell the outer loop to break out of park / sleep and retry.
            CtrlOutcome::ExitSession("operator connect — kick reopen".into())
        }
    }
}

/// A write in progress. `written` advances as the device accepts bytes.
struct PendingWrite {
    data: Vec<u8>,
    written: usize,
    head_before: u64,
    ack: tokio::sync::oneshot::Sender<Result<u64, std::io::Error>>,
    /// Give up if no byte is accepted before this; pushed back on progress.
    stall_deadline: tokio::time::Instant,
}

impl PendingWrite {
    /// Report that the port went away before the write finished.
    fn fail_disconnected(self) {
        let err = if self.written == 0 {
            std::io::Error::new(std::io::ErrorKind::NotConnected, "device disconnected")
        } else {
            // Not `NotConnected`: clients may retry that one verbatim, which
            // would send the accepted prefix twice.
            std::io::Error::other(format!(
                "device disconnected mid-write ({} of {} bytes sent)",
                self.written,
                self.data.len()
            ))
        };
        let _ = self.ack.send(Err(err));
    }
}

/// How long a write may make no progress before we give up on it. The kernel
/// may only report a full tty output buffer writable again once it has nearly
/// drained, so allow for two 4 KiB buffers at 10 bits/byte on top of a fixed
/// margin.
fn write_stall_limit(baud: u32) -> Duration {
    Duration::from_secs(5) + Duration::from_secs_f64(2.0 * 4096.0 * 10.0 / baud.max(1) as f64)
}

enum IoEvent {
    Wrote(std::io::Result<usize>),
    Read(std::io::Result<usize>),
}

impl SerialPort {
    /// Wait for whichever comes first: the device accepting part of `out` (if
    /// any), or input arriving into `buf`. Waiting on both at once is what
    /// keeps output visible while the device refuses input. Cancel-safe.
    async fn next_io(&mut self, out: Option<&[u8]>, buf: &mut [u8]) -> IoEvent {
        std::future::poll_fn(|cx| {
            if let Some(out) = out {
                if let Poll::Ready(r) = self.poll_write(cx, out) {
                    return Poll::Ready(IoEvent::Wrote(r));
                }
            }
            self.poll_read(cx, buf).map(IoEvent::Read)
        })
        .await
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, data: &[u8]) -> Poll<std::io::Result<usize>> {
        match self {
            SerialPort::Real(s) => Pin::new(s).poll_write(cx, data),
            SerialPort::Fd(p) => p.poll_write(cx, data),
        }
    }

    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        match self {
            SerialPort::Real(s) => {
                let mut rb = ReadBuf::new(buf);
                Pin::new(s).poll_read(cx, &mut rb).map_ok(|()| rb.filled().len())
            }
            SerialPort::Fd(p) => p.poll_read(cx, buf),
        }
    }

    /// Throw away bytes the kernel still holds for the device. Closing a real
    /// tty otherwise blocks while it tries to drain them, which never finishes
    /// if the device isn't accepting input.
    fn discard_output(&mut self) {
        if let SerialPort::Real(s) = self {
            use tokio_serial::SerialPort as _;
            let _ = s.clear(tokio_serial::ClearBuffer::Output);
        }
    }
}

/// Per-session IO loop. Returns when the device disconnects (or we're forced
/// to reconnect). The string is a short reason for diagnostics.
async fn run_io_session(
    mut port: SerialPort,
    buffer: &RingBuffer,
    rx: &mut mpsc::Receiver<WriteJob>,
    ctrl_rx: &mut mpsc::Receiver<ControlMsg>,
    cfg: &Arc<Mutex<SerialConfig>>,
    state: &Arc<Mutex<DeviceState>>,
    force_reconnect: &Notify,
) -> String {
    let mut pending: Option<PendingWrite> = None;
    let reason = io_loop(
        &mut port, &mut pending, buffer, rx, ctrl_rx, cfg, state, force_reconnect,
    )
    .await;
    if let Some(w) = pending {
        w.fail_disconnected();
        port.discard_output();
    }
    reason
}

#[allow(clippy::too_many_arguments)]
async fn io_loop(
    port: &mut SerialPort,
    pending: &mut Option<PendingWrite>,
    buffer: &RingBuffer,
    rx: &mut mpsc::Receiver<WriteJob>,
    ctrl_rx: &mut mpsc::Receiver<ControlMsg>,
    cfg: &Arc<Mutex<SerialConfig>>,
    state: &Arc<Mutex<DeviceState>>,
    force_reconnect: &Notify,
) -> String {
    let next_stall_deadline =
        || tokio::time::Instant::now() + write_stall_limit(cfg.lock().baud);
    let mut read_buf = [0u8; 4096];
    let kicked = force_reconnect.notified();
    tokio::pin!(kicked);
    loop {
        let stall_deadline = pending.as_ref().map(|w| w.stall_deadline);
        let out = pending.as_ref().map(|w| &w.data[w.written..]);
        tokio::select! {
            biased;
            _ = &mut kicked => return "forced reconnect".to_string(),
            msg = ctrl_rx.recv() => {
                let Some(msg) = msg else { return "control channel closed".into() };
                let outcome = match (msg, &mut *port) {
                    // Needs the whole port: it reads while it waits.
                    (ControlMsg::DriveLines { steps, ack }, port) => {
                        match drive_lines(port, steps, ack, buffer, cfg).await {
                            Ok(()) => CtrlOutcome::Continue,
                            Err(reason) => CtrlOutcome::ExitSession(reason),
                        }
                    }
                    (msg, SerialPort::Real(s)) => handle_ctrl_real(s, msg, cfg, state).await,
                    (msg, SerialPort::Fd(_)) => handle_ctrl_fd(msg, cfg, state).await,
                };
                if let CtrlOutcome::ExitSession(reason) = outcome {
                    return reason;
                }
                // A long BREAK or line sequence shouldn't count against the write.
                if let Some(w) = pending.as_mut() {
                    w.stall_deadline = next_stall_deadline();
                }
            }
            job = rx.recv(), if pending.is_none() => {
                let Some(WriteJob { data, ack }) = job else {
                    return "writer channel closed".into();
                };
                let (head_before, _) = buffer.snapshot_seqs();
                if data.is_empty() {
                    let _ = ack.send(Ok(head_before));
                    continue;
                }
                *pending = Some(PendingWrite {
                    data,
                    written: 0,
                    head_before,
                    ack,
                    stall_deadline: next_stall_deadline(),
                });
            }
            // Checked before IO so a chatty device can't postpone it forever.
            _ = async { tokio::time::sleep_until(stall_deadline.unwrap()).await },
                if stall_deadline.is_some() =>
            {
                let w = pending.take().expect("deadline implies a pending write");
                tracing::warn!(
                    written = w.written, total = w.data.len(),
                    "device is not accepting input; dropping write"
                );
                let stalled = |sent: usize, total: usize| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "device is not accepting input ({sent} of {total} bytes sent) — \
                             check flow control / wiring"
                        ),
                    )
                };
                let _ = w.ack.send(Err(stalled(w.written, w.data.len())));
                // Fail what queued up behind it too, rather than making each
                // job wait out its own stall.
                while let Ok(job) = rx.try_recv() {
                    let _ = job.ack.send(Err(stalled(0, job.data.len())));
                }
            }
            ev = port.next_io(out, &mut read_buf) => match ev {
                IoEvent::Read(Ok(0)) => return "EOF".to_string(),
                IoEvent::Read(Ok(n)) => buffer.push(&read_buf[..n]),
                IoEvent::Read(Err(e)) => return format!("read error: {e}"),
                IoEvent::Wrote(res) => {
                    let mut w = pending.take().expect("wrote implies a pending write");
                    match res {
                        Ok(n) => {
                            w.written += n;
                            if w.written == w.data.len() {
                                let _ = w.ack.send(Ok(w.head_before));
                            } else {
                                if n > 0 {
                                    w.stall_deadline = next_stall_deadline();
                                }
                                *pending = Some(w);
                            }
                        }
                        Err(e) => {
                            let _ = w.ack.send(Err(e));
                            return "write error".to_string();
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;

    /// What is "plugged in" in the test below.
    static PLUGGED: Mutex<Vec<(String, &str)>> = Mutex::new(Vec::new());

    fn plugged() -> Vec<UsbPort> {
        let list = PLUGGED.lock();
        list.iter().map(|(p, u)| UsbPort { path: p.clone(), usb: u.parse().unwrap() }).collect()
    }

    /// A PTY: the board's end, and the path of the port.
    fn board() -> (OwnedFd, String) {
        let (mut m, mut s) = (-1, -1);
        let mut name = [0 as libc::c_char; 256];
        // SAFETY: the out-params are valid, and each fd gets one owner.
        unsafe {
            assert_eq!(libc::openpty(&mut m, &mut s, null_mut(), null_mut(), null_mut()), 0);
            assert_eq!(libc::ttyname_r(s, name.as_mut_ptr(), name.len()), 0);
            libc::close(s);
            let path = std::ffi::CStr::from_ptr(name.as_ptr()).to_str().unwrap().to_string();
            (OwnedFd::from_raw_fd(m), path)
        }
    }

    async fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(Instant::now() < deadline, "never happened: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// ttyUSB0 is pulled out and comes back as ttyUSB1, while another board has
    /// taken the name ttyUSB0. Only known by path, as with `-D /dev/ttyUSB0`.
    #[tokio::test]
    async fn reconnects_to_a_board_whose_port_was_renamed() {
        let (board_a, old_path) = board();
        *PLUGGED.lock() = vec![(old_path.clone(), "10c4:ea60:A")];
        let cfg = Arc::new(Mutex::new(SerialConfig {
            path: old_path.clone(),
            baud: 115200,
            data_bits: DataBits::Eight,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow_control: FlowControl::None,
        }));
        let state = Arc::new(Mutex::new(DeviceState::new_disconnected()));
        let (events, mut seen) = broadcast::channel(8);
        let target = Target { path: old_path, usb: None, pinned: false };
        let locator = Locator::new("a", target, Arc::default(), plugged);
        let (writer, _control, task) = spawn(
            locator, cfg.clone(), RingBuffer::new(1024), state.clone(),
            Arc::default(), Arc::default(), events,
        );
        until("first open", || state.lock().connected).await;

        let (_board_b, other_path) = board();
        let (board_a2, new_path) = board();
        *PLUGGED.lock() =
            vec![(other_path, "10c4:ea60:B"), (new_path.clone(), "10c4:ea60:A")];
        drop(board_a);
        until("reopen", || state.lock().connected && cfg.lock().path == new_path).await;

        writer.write(b"hi".to_vec()).await.unwrap();
        let mut buf = [0u8; 2];
        // SAFETY: the fd is open and the buffer is as long as stated.
        assert_eq!(unsafe { libc::read(board_a2.as_raw_fd(), buf.as_mut_ptr().cast(), 2) }, 2);
        assert_eq!(&buf, b"hi");

        let mut last = None;
        while let Ok(e) = seen.try_recv() {
            last = Some(e);
        }
        assert_eq!(last.unwrap().detail, Some(format!("now at {new_path}")));
        task.abort();
    }
}
