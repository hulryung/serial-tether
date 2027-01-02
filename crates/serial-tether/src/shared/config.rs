//! The file `tether start` writes and `tetherd` reads: which boards there are.
//!
//! ```toml
//! [device.board0]
//! port = "/dev/ttyUSB0"
//! baud = 115200
//! ```
//!
//! A device takes the keys of an inline `-D` spec (`shell`, `prompt`, `pty`, ...)
//! plus `port`. Their values are checked in one place, the daemon.

use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, TableLike};

/// A device as written: its name, and `(key, value)` pairs. `port` is always
/// among them. A bare flag (`pty = true`) has no value.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceEntry {
    pub id: String,
    pub port: String,
    pub options: Vec<(String, Option<String>)>,
}

impl DeviceEntry {
    #[allow(dead_code)] // the daemon goes through all of them
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.iter().find(|(k, _)| k == key)?.1.as_deref()
    }
}

#[derive(Debug, Default)]
pub struct Config {
    /// For devices without one of their own.
    pub baud: Option<u32>,
    pub tcp: Option<String>,
    pub auth_token: Option<String>,
    pub buffer_capacity: Option<usize>,
    /// In the order of the file.
    pub devices: Vec<DeviceEntry>,
}

/// `$XDG_CONFIG_HOME/tether/config.toml`, by default under `~/.config`, on
/// macOS too. `None` without a home directory.
pub fn default_path() -> Option<PathBuf> {
    Some(xdg_dir("XDG_CONFIG_HOME", ".config")?.join("tether/config.toml"))
}

/// The directory in `var`, or `fallback` in the home directory.
pub fn xdg_dir(var: &str, fallback: &str) -> Option<PathBuf> {
    let absolute = |v: &str| std::env::var_os(v).map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(var).or_else(|| Some(absolute("HOME")?.join(fallback)))
}

impl Config {
    #[allow(dead_code)] // the client edits the document itself
    pub fn load(path: &Path) -> Result<Self, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let doc = text.parse().map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_doc(&doc).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn from_doc(doc: &DocumentMut) -> Result<Self, String> {
        let mut c = Self::default();
        for (key, item) in doc.iter() {
            match key {
                "baud" => c.baud = Some(number(key, item)?),
                "buffer_capacity" => c.buffer_capacity = Some(number(key, item)?),
                "tcp" => c.tcp = Some(string(key, item)?),
                "auth_token" => c.auth_token = Some(string(key, item)?),
                "device" => {
                    let table = item.as_table_like().ok_or("`device` must be a table: [device.NAME]")?;
                    for (id, item) in table.iter() {
                        let t = item
                            .as_table_like()
                            .ok_or_else(|| format!("device.{id} must be a table: [device.{id}]"))?;
                        c.devices.push(device(id, t)?);
                    }
                }
                other => {
                    return Err(format!(
                        "unknown key `{other}` (want baud, tcp, auth_token, buffer_capacity or [device.NAME])"
                    ))
                }
            }
        }
        // A random one would be different after every start.
        if c.tcp.is_some() && c.auth_token.is_none() {
            return Err("`tcp` needs an `auth_token` for clients to use".into());
        }
        Ok(c)
    }
}

fn device(id: &str, table: &dyn TableLike) -> Result<DeviceEntry, String> {
    let mut port = None;
    let mut options = Vec::new();
    for (key, item) in table.iter() {
        let name = format!("device.{id}.{key}");
        if key == "port" {
            port = Some(string(&name, item)?);
        } else if let Some(on) = item.as_bool() {
            if on {
                options.push((key.to_string(), None));
            }
        } else if let Some(n) = item.as_integer() {
            options.push((key.to_string(), Some(n.to_string())));
        } else {
            options.push((key.to_string(), Some(string(&name, item)?)));
        }
    }
    let port = port.filter(|p| !p.is_empty()).ok_or_else(|| format!("device.{id} has no `port`"))?;
    Ok(DeviceEntry { id: id.to_string(), port, options })
}

fn string(name: &str, item: &Item) -> Result<String, String> {
    item.as_str().map(String::from).ok_or_else(|| format!("`{name}` must be a quoted string"))
}

fn number<T: TryFrom<i64>>(name: &str, item: &Item) -> Result<T, String> {
    item.as_integer()
        .and_then(|n| T::try_from(n).ok())
        .ok_or_else(|| format!("`{name}` must be a positive number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Result<Config, String> {
        Config::from_doc(&s.parse().unwrap())
    }

    #[test]
    fn reads_devices_with_their_options() {
        let c = parse(
            "baud = 9600\n[device.a]\nport = '/dev/ttyUSB0'\nbaud = 921600\npty = true\n\
             [device.'b 2']\nport = '/dev/ttyUSB1'\nprompt = 'x, y> '\n",
        )
        .unwrap();
        assert_eq!(c.baud, Some(9600));
        assert_eq!(c.devices[0].option("baud"), Some("921600"));
        assert!(c.devices[0].options.contains(&("pty".into(), None)));
        assert_eq!(c.devices[1].id, "b 2");
        assert_eq!(c.devices[1].option("prompt"), Some("x, y> "));
    }

    #[test]
    fn explains_mistakes() {
        for (text, want) in [
            ("bauds = 1", "unknown key `bauds`"),
            ("baud = -1", "positive number"),
            ("[device.a]\nbaud = 1", "no `port`"),
            ("[device.a]\nport = 3", "quoted string"),
            ("tcp = '0.0.0.0:5557'", "auth_token"),
        ] {
            let e = parse(text).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        }
    }
}
