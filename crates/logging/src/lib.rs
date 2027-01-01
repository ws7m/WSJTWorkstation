//! ADIF records and WSJT-X compatible UDP log messages.

mod database;
mod logbook;
mod pskreporter;
mod time;
mod udp;

pub use database::Database;
pub use logbook::{Logbook, adif_file};
pub use pskreporter::{PskReporter, Reporter, Spot};
pub use time::Utc;
pub use udp::{Broadcaster, PORT};

/// A completed contact.
#[derive(Clone, Debug, PartialEq)]
pub struct Qso {
    pub call: String,
    pub grid: String,
    /// "FT8", "FT4" or another WSJT-X mode name.
    pub mode: String,
    pub report_sent: String,
    pub report_received: String,
    pub start: Utc,
    pub end: Utc,
    /// Actual transmit frequency: dial plus audio offset.
    pub freq_hz: u64,
    /// ADIF band name such as "20m".
    pub band: String,
    pub my_call: String,
    pub my_grid: String,
    pub tx_power: String,
    pub comment: String,
    /// The POTA park we are in, such as "US-1234", or empty.
    pub my_park: String,
}

impl Qso {
    /// One ADIF record, using the same fields WSJT-X writes.
    pub fn to_adif(&self) -> String {
        let mut out = String::new();
        let mut field = |name: &str, value: &str| {
            // ADIF text is ASCII and its lengths count characters.
            let value: String = value.chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).collect();
            if !value.is_empty() {
                out += &format!("<{name}:{}>{value} ", value.len());
            }
        };
        field("call", &self.call);
        field("gridsquare", &self.grid);
        if matches!(self.mode.as_str(), "FT4" | "FST4" | "Q65") {
            field("mode", "MFSK");
            field("submode", &self.mode);
        } else {
            field("mode", &self.mode);
        }
        field("rst_sent", &self.report_sent);
        field("rst_rcvd", &self.report_received);
        field("qso_date", &self.start.date());
        field("time_on", &self.start.time());
        field("qso_date_off", &self.end.date());
        field("time_off", &self.end.time());
        field("band", &self.band);
        field("freq", &format!("{}.{:06}", self.freq_hz / 1_000_000, self.freq_hz % 1_000_000));
        field("station_callsign", &self.my_call);
        field("my_gridsquare", &self.my_grid);
        field("tx_pwr", &self.tx_power);
        field("comment", &self.comment);
        if !self.my_park.is_empty() {
            field("my_sig", "POTA");
            field("my_sig_info", &self.my_park);
        }
        out + "<eor>"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_adif() {
        let mut qso = Qso {
            call: "W9XYZ".into(),
            grid: "EN37".into(),
            mode: "FT4".into(),
            report_sent: "-11".into(),
            report_received: "+02".into(),
            start: Utc::from_unix_ms(1_798_675_200_000),
            end: Utc::from_unix_ms(1_798_675_261_000),
            freq_hz: 14_081_234,
            band: "20m".into(),
            my_call: "K1ABC".into(),
            my_grid: "FN42".into(),
            tx_power: String::new(),
            comment: "caf\u{e9}".into(),
            my_park: String::new(),
        };
        assert_eq!(
            qso.to_adif(),
            "<call:5>W9XYZ <gridsquare:4>EN37 <mode:4>MFSK <submode:3>FT4 <rst_sent:3>-11 <rst_rcvd:3>+02 \
             <qso_date:8>20261231 <time_on:6>000000 <qso_date_off:8>20261231 <time_off:6>000101 \
             <band:3>20m <freq:9>14.081234 <station_callsign:5>K1ABC <my_gridsquare:4>FN42 <comment:4>caf? <eor>"
        );
        qso.my_park = "US-1234".into();
        assert!(qso.to_adif().ends_with("<comment:4>caf? <my_sig:4>POTA <my_sig_info:7>US-1234 <eor>"));
    }
}
