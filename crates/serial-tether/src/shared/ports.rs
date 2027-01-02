//! Which physical USB port is meant, whatever the system calls it today.
//!
//! Compiled into both binaries: `tether start` records a board's USB identity,
//! `tetherd` finds the board by it.

use std::fmt;
use std::str::FromStr;

/// What a USB serial port says about itself. Written `VID:PID[:SERIAL][#IF]`,
/// e.g. `10c4:ea60:0001`; `#IF` tells the ports of a multi-port adapter apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbId {
    pub vid: u16,
    pub pid: u16,
    /// Cheap adapters have none, or all the same one.
    pub serial: Option<String>,
    pub interface: Option<u8>,
}

impl UsbId {
    /// Same device as far as it tells us, whichever of its ports.
    fn same_device(&self, other: &Self) -> bool {
        (self.vid, self.pid, &self.serial) == (other.vid, other.pid, &other.serial)
    }

    /// An interface number left out on either side matches any.
    pub fn matches(&self, other: &Self) -> bool {
        self.same_device(other)
            && (self.interface.is_none()
                || other.interface.is_none()
                || self.interface == other.interface)
    }
}

impl fmt::Display for UsbId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vid, self.pid)?;
        if let Some(s) = &self.serial {
            write!(f, ":{s}")?;
        }
        if let Some(i) = self.interface {
            write!(f, "#{i}")?;
        }
        Ok(())
    }
}

impl FromStr for UsbId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("invalid usb {s:?} (want VID:PID or VID:PID:SERIAL, VID and PID in hex)");
        let (rest, interface) = match s.rsplit_once('#') {
            Some((rest, n)) => (rest, Some(n.parse().map_err(|_| bad())?)),
            None => (s, None),
        };
        // The serial number may have colons of its own: an ESP32's is its MAC.
        let mut parts = rest.splitn(3, ':');
        let mut hex = || parts.next().and_then(|p| u16::from_str_radix(p, 16).ok()).ok_or_else(bad);
        let (vid, pid) = (hex()?, hex()?);
        let serial = parts.next().filter(|s| !s.is_empty()).map(String::from);
        Ok(Self { vid, pid, serial, interface })
    }
}

/// A USB serial port present right now.
#[derive(Debug, Clone)]
pub struct UsbPort {
    pub path: String,
    pub usb: UsbId,
}

/// The USB serial ports of this machine. Empty if they can't be listed.
pub fn usb_ports() -> Vec<UsbPort> {
    // serialport panics without it (some containers).
    if cfg!(target_os = "linux") && !std::path::Path::new("/sys/class/tty").is_dir() {
        return Vec::new();
    }
    let ports = tokio_serial::available_ports().unwrap_or_default();
    ports
        .into_iter()
        .filter_map(|p| match p.port_type {
            tokio_serial::SerialPortType::UsbPort(i) => Some(UsbPort {
                path: p.port_name,
                usb: UsbId {
                    vid: i.vid,
                    pid: i.pid,
                    serial: i.serial_number.filter(|s| !s.is_empty()),
                    interface: i.interface,
                },
            }),
            _ => None,
        })
        .collect()
}

/// The identity of the adapter at `path`. `None` for anything but a plain
/// device node: a symlink (`/dev/serial/by-path/...`, a udev rule) is already
/// somebody's choice of a name that stays put, so follow the link instead.
pub fn usb_id_of(path: &str, ports: &[UsbPort]) -> Option<UsbId> {
    ports.iter().find(|p| p.path == path).map(|p| p.usb.clone())
}

/// How a board is looked up.
#[derive(Debug, Clone)]
pub struct Target {
    /// The name it was configured with.
    pub path: String,
    pub usb: Option<UsbId>,
    /// `usb` was configured, so nothing else will do. Otherwise it was only
    /// noticed while the port was open, and whatever turns up under `path` is
    /// accepted too: another adapter, or the same board in its bootloader.
    pub pinned: bool,
}

/// The path to open for `target`, or why there is none.
///
/// `others` are the other boards of this daemon: their identity, and the port
/// they have open. A board never takes the port of another.
pub fn locate(
    target: &Target,
    ports: &[UsbPort],
    others: &[(Option<UsbId>, Option<String>)],
) -> Result<String, String> {
    let Some(usb) = &target.usb else { return Ok(target.path.clone()) };
    let open_elsewhere =
        |path: &str| others.iter().any(|(_, open)| open.as_deref() == Some(path));
    // macOS lists every port twice, as /dev/cu.* and /dev/tty.*.
    let dial_in = target.path.starts_with("/dev/tty.");
    let found: Vec<&UsbPort> = ports
        .iter()
        .filter(|p| usb.matches(&p.usb) && !open_elsewhere(&p.path))
        .filter(|p| p.path.starts_with("/dev/tty.") == dial_in)
        .collect();
    if found.iter().any(|p| p.path == target.path) {
        return Ok(target.path.clone());
    }
    match found[..] {
        [one] => Ok(one.path.clone()),
        [] if target.pinned => Err(format!("not plugged in (USB {usb})")),
        [] => {
            let now_there = usb_id_of(&target.path, ports);
            let belongs_to_other = now_there.is_some_and(|there| {
                others.iter().any(|(id, _)| id.as_ref().is_some_and(|id| id.matches(&there)))
            });
            if belongs_to_other || open_elsewhere(&target.path) {
                return Err(format!("not plugged in ({} is another board now)", target.path));
            }
            Ok(target.path.clone())
        }
        _ => Err(format!(
            "can't tell which port it is: {} all say they are USB {usb}",
            found.iter().map(|p| p.path.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(path: &str, usb: &str) -> UsbPort {
        UsbPort { path: path.into(), usb: usb.parse().unwrap() }
    }
    fn target(path: &str, usb: &str, pinned: bool) -> Target {
        Target { path: path.into(), usb: Some(usb.parse().unwrap()), pinned }
    }

    #[test]
    fn usb_id_round_trips() {
        for s in ["1a86:7523", "10c4:ea60:0001", "303a:1001:F4:12:FA:00:11:22", "0403:6010:FT1#1"] {
            assert_eq!(s.parse::<UsbId>().unwrap().to_string(), s);
        }
        for s in ["", "10c4", "zzzz:0001", "10c4:ea60#x"] {
            assert!(s.parse::<UsbId>().is_err(), "{s}");
        }
    }

    #[test]
    fn follows_a_board_to_its_new_name() {
        let ports = [port("/dev/ttyUSB1", "10c4:ea60:A"), port("/dev/ttyUSB2", "10c4:ea60:B")];
        for pinned in [true, false] {
            let t = target("/dev/ttyUSB0", "10c4:ea60:A", pinned);
            assert_eq!(locate(&t, &ports, &[]).unwrap(), "/dev/ttyUSB1");
        }
    }

    #[test]
    fn a_pinned_board_ignores_a_stranger_under_its_name() {
        let ports = [port("/dev/ttyUSB0", "10c4:ea60:B")];
        let t = target("/dev/ttyUSB0", "10c4:ea60:A", true);
        assert!(locate(&t, &ports, &[]).unwrap_err().contains("not plugged in"));
        // By path only, as before: whatever is there.
        let t = target("/dev/ttyUSB0", "10c4:ea60:A", false);
        assert_eq!(locate(&t, &ports, &[]).unwrap(), "/dev/ttyUSB0");
    }

    #[test]
    fn never_takes_the_port_of_another_board() {
        let other = "10c4:ea60:B".parse().ok();
        let t = target("/dev/ttyUSB0", "10c4:ea60:A", false);
        // Not even before the other one has opened it again.
        let ports = [port("/dev/ttyUSB0", "10c4:ea60:B")];
        assert!(locate(&t, &ports, &[(other, None)]).is_err());

        // Identical adapters without a serial number: the one that's left.
        let t = target("/dev/ttyUSB0", "1a86:7523", true);
        let ports = [port("/dev/ttyUSB1", "1a86:7523"), port("/dev/ttyUSB2", "1a86:7523")];
        assert!(locate(&t, &ports, &[]).unwrap_err().contains("can't tell"));
        let others = [("1a86:7523".parse().ok(), Some("/dev/ttyUSB1".to_string()))];
        assert_eq!(locate(&t, &ports, &others).unwrap(), "/dev/ttyUSB2");
    }

    #[test]
    fn tells_the_ports_of_one_adapter_apart() {
        let ports = [port("/dev/ttyUSB2", "0403:6010:F#0"), port("/dev/ttyUSB3", "0403:6010:F#1")];
        let t = target("/dev/ttyUSB1", "0403:6010:F#1", true);
        assert_eq!(locate(&t, &ports, &[]).unwrap(), "/dev/ttyUSB3");
    }

    #[test]
    fn keeps_to_the_macos_call_out_names() {
        let ports = [port("/dev/cu.usbmodem2", "0483:374b:X"), port("/dev/tty.usbmodem2", "0483:374b:X")];
        let t = target("/dev/cu.usbmodem1", "0483:374b:X", true);
        assert_eq!(locate(&t, &ports, &[]).unwrap(), "/dev/cu.usbmodem2");
    }
}
