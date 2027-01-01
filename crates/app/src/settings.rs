//! Settings, kept in a small text file of "name = value" lines.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::{env, fs, io};

use modem::Mode;

/// The kinds of radio we can be told to use.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RadioKind {
    #[default]
    Flex,
    /// Through the SDR-Control program.
    Icom,
}

impl RadioKind {
    pub const ALL: [RadioKind; 2] = [RadioKind::Flex, RadioKind::Icom];

    pub fn name(self) -> &'static str {
        match self {
            RadioKind::Flex => "FlexRadio",
            RadioKind::Icom => "Icom",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub call: String,
    pub grid: String,
    pub radio: RadioKind,
    /// Address of the Flex; empty means find it on the network.
    pub flex_ip: String,
    /// Where SDR-Control takes CI-V commands for the Icom.
    pub icom_ip: String,
    pub icom_port: String,
    /// The Icom's CI-V address, in hex.
    pub icom_civ: String,
    /// Sound devices for the Icom, by name.
    pub icom_audio_in: String,
    pub icom_audio_out: String,
    pub antenna: String,
    /// The POTA park we are in, added to every contact logged; may be empty.
    pub park: String,
    /// A whole number the operator chose for this activation; may be empty.
    pub pota_session: String,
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
            radio: RadioKind::Flex,
            flex_ip: String::new(),
            icom_ip: String::new(),
            icom_port: String::new(),
            icom_civ: String::new(),
            icom_audio_in: String::new(),
            icom_audio_out: String::new(),
            antenna: String::new(),
            park: String::new(),
            pota_session: String::new(),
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

    /// What the connection depends on, for the radio in use.
    pub fn connection(&self) -> (RadioKind, [&str; 5]) {
        match self.radio {
            RadioKind::Flex => (self.radio, [&self.flex_ip, "", "", "", ""]),
            RadioKind::Icom => (self.radio, [&self.icom_ip, &self.icom_port, &self.icom_civ, &self.icom_audio_in, &self.icom_audio_out]),
        }
    }

    /// Where to reach the Icom, and its CI-V address. Fails with what is missing.
    pub fn icom(&self) -> Result<(SocketAddr, u8), String> {
        let missing = |what: &str| format!("Enter the Icom's {what} in Settings");
        let ip: IpAddr = self.icom_ip.parse().map_err(|_| missing("IP address"))?;
        let port = Some(&self.icom_port).filter(|p| valid_port(p)).and_then(|p| p.parse().ok()).ok_or_else(|| missing("control port"))?;
        let civ = Some(&self.icom_civ).filter(|a| valid_civ(a)).and_then(|a| u8::from_str_radix(a, 16).ok()).ok_or_else(|| missing("CI-V address"))?;
        if self.icom_audio_in.is_empty() || self.icom_audio_out.is_empty() {
            return Err(missing("receive and transmit audio devices"));
        }
        Ok((SocketAddr::new(ip, port), civ))
    }

    /// The POTA session number, if one is entered.
    pub fn session(&self) -> Option<i64> {
        self.pota_session.parse().ok()
    }

    fn text(&self) -> String {
        let clean = |s: &str| s.replace(['\n', '\r'], " ");
        format!(
            "call = {}\ngrid = {}\nradio = {}\nradio_ip = {}\nicom_ip = {}\nicom_port = {}\nicom_civ = {}\nicom_audio_in = {}\nicom_audio_out = {}\nantenna = {}\npark = {}\npota_session = {}\npsk_reporter = {}\nlog_address = {}\npower = {}\nsignals = {}\nmode = {}\nwaterfall_height = {}\nflex_client_id = {}\n",
            clean(&self.call), clean(&self.grid), self.radio.name(), clean(&self.flex_ip), clean(&self.icom_ip), clean(&self.icom_port), clean(&self.icom_civ),
            clean(&self.icom_audio_in), clean(&self.icom_audio_out), clean(&self.antenna), clean(&self.park), clean(&self.pota_session),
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
                "radio" => s.radio = RadioKind::ALL.into_iter().find(|k| k.name() == value).unwrap_or_default(),
                "radio_ip" => s.flex_ip = value.into(), // its name from before there was a choice
                "icom_ip" => s.icom_ip = value.into(),
                "icom_port" => s.icom_port = value.into(),
                "icom_civ" => s.icom_civ = value.into(),
                "icom_audio_in" => s.icom_audio_in = value.into(),
                "icom_audio_out" => s.icom_audio_out = value.into(),
                "antenna" => s.antenna = value.into(),
                "park" => s.park = value.into(),
                "pota_session" => s.pota_session = value.into(),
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

/// An IP address, with or without a port.
pub fn valid_address(a: &str) -> bool {
    a.parse::<IpAddr>().is_ok() || a.parse::<SocketAddr>().is_ok()
}

/// A port number, 1 to 65535.
pub fn valid_port(p: &str) -> bool {
    p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0)
}

/// A radio's CI-V address: two hex digits, 01 to DF.
pub fn valid_civ(a: &str) -> bool {
    a.len() == 2 && a.bytes().all(|b| b.is_ascii_hexdigit()) && u8::from_str_radix(a, 16).is_ok_and(|n| (0x01..=0xDF).contains(&n))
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
            radio: RadioKind::Icom,
            flex_ip: "192.168.1.50".into(),
            icom_ip: "127.0.0.1".into(),
            icom_port: "40002".into(),
            icom_civ: "94".into(),
            icom_audio_in: "Radio In".into(),
            icom_audio_out: "Radio Out".into(),
            antenna: "Dipole = 10 m up".into(),
            park: "US-1234".into(),
            pota_session: "48213".into(),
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
        // From before there was a choice of radio.
        let old = Settings::parse("radio_ip = 192.168.1.50");
        assert_eq!((old.radio, old.flex_ip.as_str()), (RadioKind::Flex, "192.168.1.50"));
    }

    #[test]
    fn says_what_the_icom_needs() {
        let mut s = Settings::default();
        let lacks = |s: &Settings, what: &str| assert!(s.icom().is_err_and(|e| e.contains(what)), "{what}");
        lacks(&s, "IP address");
        s.icom_ip = "127.0.0.1".into();
        lacks(&s, "control port");
        s.icom_port = "40002".into();
        lacks(&s, "CI-V address");
        s.icom_civ = "B6".into();
        s.icom_audio_in = "Radio In".into();
        lacks(&s, "audio devices");
        s.icom_audio_out = "Radio Out".into();
        assert_eq!(s.icom(), Ok((([127, 0, 0, 1], 40002).into(), 0xB6)));
    }

    #[test]
    fn checks_call_and_grid() {
        assert!(valid_call("K1ABC") && valid_call("VP2E/K1ABC") && !valid_call("K1 ABC") && !valid_call("ABC"));
        assert!(valid_grid("FN42") && valid_grid("FN42ab") && !valid_grid("ZZ42") && !valid_grid("FN4"));
        assert!(valid_park("US-1234") && valid_park("US-12345") && valid_park("3D2-0001"));
        assert!(valid_session("0") && valid_session(&"9".repeat(18)));
        assert!(["", "-1", "1.5", "12a", &"9".repeat(19)].iter().all(|s| !valid_session(s)));
        assert!(["1", "50002", "65535"].iter().all(|p| valid_port(p)));
        assert!(["", "0", "65536", "+80", "-1", "8.0", "x"].iter().all(|p| !valid_port(p)));
        assert!(["94", "a2", "01", "DF"].iter().all(|a| valid_civ(a)));
        assert!(["", "9", "94h", "0x94", "00", "E0", "+4", "GG"].iter().all(|a| !valid_civ(a)));
        assert!(valid_address("10.0.0.5") && valid_address("127.0.0.1:4532") && !valid_address("10.0.0") && !valid_address("radio"));
        assert!(["", "US1234", "US-123", "us-1234", "US-1234,US-5678"].iter().all(|p| !valid_park(p)));
    }
}
