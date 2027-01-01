//! `tether reset`: DTR/RTS sequences.

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::Framed;

use tether_protocol::{DriveLinesParams, LineStep, NdjsonCodec};

use crate::rpc::{call, is_method_not_found, CliError};

/// esptool's "tight" sequence: release reset while GPIO0 is held low, so the
/// ROM bootloader starts. Both lines always change together.
pub const RESET_ESP32_DOWNLOAD: &str =
    "dtr=0+rts=0 dtr=1+rts=1 dtr=0+rts=1 wait=100 dtr=1+rts=0 wait=50 dtr=0+rts=0";

/// esptool's hard reset, with DTR released first: it is asserted from opening
/// the port, and the auto-reset circuit ignores RTS while it is. Uses the
/// longer pulse esptool picks for native-USB chips; it suits the others too.
pub const RESET_ESP32_RUN: &str = "dtr=0+rts=0 rts=1 wait=200 rts=0";

/// esptool's sequence for the built-in USB-Serial/JTAG port (C3, S3, C6, …).
/// That peripheral decodes the lines itself and wants to pass through (1,1).
pub const RESET_ESP32_USB_DOWNLOAD: &str =
    "rts=0 dtr=0 wait=100 dtr=1 rts=0 wait=100 rts=1 dtr=0 rts=1 wait=100 dtr=0 rts=0";

/// Parse a reset spec into steps. Space/comma/tab separated: `dtr=0|1`,
/// `rts=0|1` (1 = asserted), `wait=<ms>`; `dtr=..+rts=..` sets both at once.
pub fn parse_reset_steps(spec: &str) -> Result<Vec<LineStep>, String> {
    let mut steps = Vec::new();
    for step in spec.split([' ', ',', '\t', '\n']).filter(|s| !s.is_empty()) {
        let mut out = LineStep::default();
        for part in step.split('+') {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| format!("bad step {step:?} (want dtr=/rts=/wait=)"))?;
            let v = v.trim();
            match k.trim() {
                "wait" | "delay" | "sleep" | "ms" if !step.contains('+') => {
                    let ms = v
                        .parse()
                        .map_err(|_| format!("bad wait value {v:?} in {step:?}"))?;
                    out.wait_ms = Some(ms);
                }
                line @ ("dtr" | "rts") => {
                    let on = match v.to_ascii_lowercase().as_str() {
                        "1" | "on" | "high" | "true" | "assert" | "asserted" => true,
                        "0" | "off" | "low" | "false" | "deassert" | "deasserted" => false,
                        _ => return Err(format!("bad line state {v:?} in {step:?} (want 0 or 1)")),
                    };
                    let slot = if line == "dtr" { &mut out.dtr } else { &mut out.rts };
                    if slot.replace(on).is_some() {
                        return Err(format!("{line} given twice in {step:?}"));
                    }
                }
                _ => return Err(format!("unknown step {step:?} (want dtr=/rts=/wait=)")),
            }
        }
        steps.push(out);
    }
    if steps.is_empty() {
        return Err("empty reset sequence".into());
    }
    Ok(steps)
}

/// Run a reset sequence on the device's real port — works even while a
/// virtual `pty` is bridging data. The daemon runs it in one go: timing doesn't
/// depend on the connection to the daemon, and killing this client half-way
/// can't leave the board held in reset.
pub async fn run_reset_sequence<S>(
    framed: &mut Framed<S, NdjsonCodec>,
    next_id: &mut i64,
    device_id: Option<&str>,
    spec: &str,
) -> Result<(), CliError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let steps = parse_reset_steps(spec).map_err(|e| CliError::Connection(format!("tether reset: {e}")))?;
    let p = DriveLinesParams { device_id: device_id.map(Into::into), steps };
    match call(framed, next_id, "drive_lines", serde_json::to_value(p).unwrap()).await {
        Ok(_) => Ok(()),
        Err(e) if is_method_not_found(&e) => Err(CliError::Protocol(
            "this tetherd is too old for `tether reset` — upgrade and restart it".into(),
        )),
        Err(e) => Err(e),
    }
}

/// What the output lines do to a board with ESP32-style auto-reset wiring, if
/// it isn't simply left running.
pub fn esp32_line_hint(dtr: bool, rts: bool) -> Option<&'static str> {
    match (dtr, rts) {
        (false, true) => Some("ESP32-style boards are held in reset with DTR=0 RTS=1"),
        (true, false) => Some("ESP32-style boards enter download mode if reset with DTR=1 RTS=0"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(dtr: Option<bool>, rts: Option<bool>, wait_ms: Option<u64>) -> LineStep {
        LineStep { dtr, rts, wait_ms }
    }

    /// A chip behind Espressif's two-transistor auto-reset circuit: EN is low
    /// only for RTS without DTR, GPIO0 only for DTR without RTS. EN rises
    /// slowly (RC), so GPIO0 is sampled at the next wait, not at the edge.
    /// Returns the boots a sequence causes (`true` = download mode).
    fn esp32_boots(spec: &str, mut dtr: bool, mut rts: bool) -> Vec<bool> {
        let mut boots = Vec::new();
        let mut in_reset = rts && !dtr;
        let mut steps = parse_reset_steps(spec).unwrap();
        steps.push(step(None, None, Some(100)));
        for s in steps {
            dtr = s.dtr.unwrap_or(dtr);
            rts = s.rts.unwrap_or(rts);
            if rts && !dtr {
                in_reset = true;
            } else if in_reset && s.wait_ms.is_some() {
                in_reset = false;
                boots.push(dtr && !rts);
            }
        }
        assert!(!in_reset, "{spec}: left in reset");
        assert!(!dtr && !rts, "{spec}: lines not left idle");
        boots
    }

    #[test]
    fn esp32_presets_boot_the_right_mode_from_any_line_state() {
        for (dtr, rts) in [(true, true), (false, false), (true, false), (false, true)] {
            // The last boot is the one that counts: starting out held in
            // reset, the first step already lets the chip go.
            assert_eq!(esp32_boots(RESET_ESP32_RUN, dtr, rts).last(), Some(&false));
            assert_eq!(esp32_boots(RESET_ESP32_DOWNLOAD, dtr, rts).last(), Some(&true));
        }
    }

    #[test]
    fn esp32_download_preset_switches_both_lines_together() {
        let steps = parse_reset_steps(RESET_ESP32_DOWNLOAD).unwrap();
        assert!(steps.iter().all(|s| s.dtr.is_some() == s.rts.is_some()), "{steps:?}");
    }

    #[test]
    fn parse_reset_steps_accepts_aliases_and_separators() {
        // commas, on/off/high/low, and wait aliases all work.
        assert_eq!(
            parse_reset_steps("rts=on,delay=10,dtr=1+rts=off").unwrap(),
            vec![
                step(None, Some(true), None),
                step(None, None, Some(10)),
                step(Some(true), Some(false), None),
            ]
        );
        assert_eq!(parse_reset_steps("dtr=low").unwrap(), vec![step(Some(false), None, None)]);
    }

    #[test]
    fn parse_reset_steps_rejects_garbage() {
        assert!(parse_reset_steps("").is_err()); // empty
        assert!(parse_reset_steps("dtr").is_err()); // no '='
        assert!(parse_reset_steps("dtr=maybe").is_err()); // bad state
        assert!(parse_reset_steps("wait=soon").is_err()); // bad ms
        assert!(parse_reset_steps("cts=1").is_err()); // unknown line
        assert!(parse_reset_steps("dtr=1+wait=5").is_err()); // '+' is for lines
        assert!(parse_reset_steps("dtr=1+dtr=0").is_err()); // same line twice
    }
}
