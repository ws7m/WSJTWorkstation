//! Settings, kept in a small text file of "name = value" lines.

use std::path::PathBuf;
use std::{env, fs, io};

use modem::Mode;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub call: String,
    pub grid: String,
    /// Radio address; empty means find it on the network.
    pub radio_ip: String,
    pub antenna: String,
    /// The POTA park we are in, added to every contact logged; may be empty.
    pub park: String,
    /// A whole number the operator chose for this activation; may be empty.
    pub pota_session: String,
    /// In CQ mode and with auto answer, call stations calling CQ POTA.
    pub auto_pota: bool,
    pub psk_reporter: bool,
    /// Where to send log messages: a computer, or a network's broadcast
    /// address. Empty means do not send.
    pub log_address: String,
    /// Power to set when we run the radio ourselves, 0 to 100.
    pub power: u32,
    /// Stations to work in one transmission, at most.
    pub signals: usize,
    pub mode: Mode,
    pub waterfall_height: f32,
    /// How the Flex recognizes us when no other program is open.
    pub flex_client_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            call: String::new(),
            grid: String::new(),
            radio_ip: String::new(),
            antenna: String::new(),
            park: String::new(),
            pota_session: String::new(),
            auto_pota: false,
            psk_reporter: false,
            log_address: String::new(),
            power: 10,
            signals: 3,
            mode: Mode::Ft8,
            waterfall_height: 120.0,
            flex_client_id: String::new(),
        }
    }
}

/// Our folder for settings and the log.
pub fn folder() -> Option<PathBuf> {
    let home = || env::var_os("HOME").map(PathBuf::from);
    let folder = if cfg!(target_os = "macos") {
        home()?.join("Library/Application Support")
    } else if cfg!(windows) {
        PathBuf::from(env::var_os("APPDATA")?)
    } else {
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| Some(home()?.join(".config")))?
    };
    Some(folder.join("WSJT-Workstation"))
}

fn file() -> Option<PathBuf> {
    Some(folder()?.join("settings.txt"))
}

impl Settings {
    pub fn load() -> Settings {
        file().and_then(|f| fs::read_to_string(f).ok()).map_or_else(Settings::default, |t| Settings::parse(&t))
    }

    pub fn save(&self) -> io::Result<()> {
        let file = file().ok_or_else(|| io::Error::other("no settings folder"))?;
        fs::create_dir_all(file.parent().expect("has a folder"))?;
        // Write a new file first, so a failure cannot leave half a file.
        let new = file.with_extension("new");
        fs::write(&new, self.text())?;
        fs::rename(new, file)
    }

    /// The POTA session number, if one is entered.
    pub fn session(&self) -> Option<i64> {
        self.pota_session.parse().ok()
    }

    fn text(&self) -> String {
        let clean = |s: &str| s.replace(['\n', '\r'], " ");
        format!(
            "call = {}\ngrid = {}\nradio_ip = {}\nantenna = {}\npark = {}\npota_session = {}\nauto_pota = {}\npsk_reporter = {}\nlog_address = {}\npower = {}\nsignals = {}\nmode = {}\nwaterfall_height = {}\nflex_client_id = {}\n",
            clean(&self.call), clean(&self.grid), clean(&self.radio_ip), clean(&self.antenna), clean(&self.park), clean(&self.pota_session), self.auto_pota,
            self.psk_reporter, clean(&self.log_address), self.power, self.signals, self.mode.name(), self.waterfall_height, clean(&self.flex_client_id)
        )
    }

    fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for (name, value) in text.lines().filter_map(|l| l.split_once('=')) {
            let value = value.trim();
            match name.trim() {
                "call" => s.call = value.into(),
                "grid" => s.grid = value.into(),
                "radio_ip" => s.radio_ip = value.into(),
                "antenna" => s.antenna = value.into(),
                "park" => s.park = value.into(),
                "pota_session" => s.pota_session = value.into(),
                "auto_pota" => s.auto_pota = value == "true",
                "psk_reporter" => s.psk_reporter = value == "true",
                "log_address" => s.log_address = value.into(),
                "power" => s.power = value.parse().unwrap_or(10).min(100),
                "signals" => s.signals = value.parse().unwrap_or(1).clamp(1, qso::MAX_SIGNALS),
                "mode" if value == "FT4" => s.mode = Mode::Ft4,
                "waterfall_height" => s.waterfall_height = value.parse().unwrap_or(120f32).clamp(60.0, 400.0),
                "flex_client_id" => s.flex_client_id = value.into(),
                _ => {}
            }
        }
        s
    }
}

pub fn valid_call(c: &str) -> bool {
    (3..=11).contains(&c.len())
        && c.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'/')
        && c.bytes().any(|b| b.is_ascii_digit())
}

/// A POTA park reference such as "US-1234".
pub fn valid_park(p: &str) -> bool {
    p.split_once('-').is_some_and(|(country, number)| {
        (1..=4).contains(&country.len())
            && country.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && (4..=5).contains(&number.len())
            && number.bytes().all(|b| b.is_ascii_digit())
    })
}

/// A whole number, zero or more, that the database can hold.
pub fn valid_session(s: &str) -> bool {
    (1..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_grid(g: &str) -> bool {
    let b = g.as_bytes();
    matches!(b.len(), 4 | 6)
        && b[..2].iter().all(|c| (b'A'..=b'R').contains(c))
        && b[2..4].iter().all(u8::is_ascii_digit)
        && b[4..].iter().all(|c| (b'a'..=b'x').contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_saving() {
        let s = Settings {
            call: "K1ABC".into(),
            grid: "FN42ab".into(),
            antenna: "Dipole = 10 m up".into(),
            park: "US-1234".into(),
            pota_session: "48213".into(),
            auto_pota: true,
            psk_reporter: true,
            log_address: "192.168.1.255".into(),
            power: 25,
            signals: 2,
            mode: Mode::Ft4,
            waterfall_height: 150.0,
            ..Default::default()
        };
        assert_eq!(Settings::parse(&s.text()), s);
        assert_eq!(Settings::parse("junk\ncall="), Settings::default());
    }

    #[test]
    fn checks_call_and_grid() {
        assert!(valid_call("K1ABC") && valid_call("VP2E/K1ABC") && !valid_call("K1 ABC") && !valid_call("ABC"));
        assert!(valid_grid("FN42") && valid_grid("FN42ab") && !valid_grid("ZZ42") && !valid_grid("FN4"));
        assert!(valid_park("US-1234") && valid_park("US-12345") && valid_park("3D2-0001"));
        assert!(valid_session("0") && valid_session(&"9".repeat(18)));
        assert!(["", "-1", "1.5", "12a", &"9".repeat(19)].iter().all(|s| !valid_session(s)));
        assert!(["", "US1234", "US-123", "us-1234", "US-1234,US-5678"].iter().all(|p| !valid_park(p)));
    }
}
