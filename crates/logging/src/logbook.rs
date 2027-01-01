//! The ADIF log file, which is the lasting record of every contact.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

use crate::{Qso, Utc};

/// What an ADIF file starts with.
const HEADER: &str = "WSJTWorkstation log\n<adif_ver:5>3.1.0 <programid:15>WSJTWorkstation <eoh>\n";

/// A whole ADIF file of these records.
pub fn adif_file<'a>(records: impl IntoIterator<Item = &'a str>) -> String {
    records.into_iter().fold(HEADER.to_string(), |file, r| file + r + "\n")
}

pub struct Logbook {
    file: PathBuf,
}

impl Logbook {
    pub fn new(file: PathBuf) -> Logbook {
        Logbook { file }
    }

    /// Add one contact at the end. Existing content is never rewritten.
    pub fn add(&self, qso: &Qso) -> io::Result<()> {
        if let Some(folder) = self.file.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut f = OpenOptions::new().create(true).append(true).open(&self.file)?;
        let mut text = String::new();
        if f.metadata()?.len() == 0 {
            text += HEADER;
        }
        text += &qso.to_adif();
        text += "\n";
        f.write_all(text.as_bytes())?;
        f.sync_all()
    }

    /// All contacts, each with its text in the file. A missing file is an empty log.
    pub fn contacts(&self) -> io::Result<Vec<(Qso, String)>> {
        let bytes = match fs::read(&self.file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            other => other?,
        };
        Ok(read_adif(&bytes))
    }
}

/// The contacts in some ADIF text, each with its own part of the text.
pub(crate) fn read_adif(bytes: &[u8]) -> Vec<(Qso, String)> {
    parse_adif(bytes).into_iter().filter_map(|(fields, text)| Some((from_fields(&fields)?, text))).collect()
}

/// Split ADIF into records of lower-case field names and their values, each
/// with its text.
fn parse_adif(bytes: &[u8]) -> Vec<(HashMap<String, String>, String)> {
    let mut records = Vec::new();
    let mut record = HashMap::new();
    let (mut at, mut start) = (0, 0);
    while let Some(open) = bytes[at..].iter().position(|b| *b == b'<').map(|i| at + i) {
        let Some(close) = bytes[open..].iter().position(|b| *b == b'>').map(|i| open + i) else { break };
        let tag = String::from_utf8_lossy(&bytes[open + 1..close]).to_lowercase();
        at = close + 1;
        match tag.as_str() {
            "eoh" => {
                record.clear();
                start = at;
            }
            "eor" => {
                let text = String::from_utf8_lossy(&bytes[start..at]).trim().to_string();
                records.push((std::mem::take(&mut record), text));
                start = at;
            }
            _ => {
                let mut parts = tag.split(':');
                let name = parts.next().unwrap_or("").to_string();
                if let Some(value) = parts.next().and_then(|n| n.parse().ok()).and_then(|n: usize| bytes.get(at..at.checked_add(n)?)) {
                    record.insert(name, String::from_utf8_lossy(value).into_owned());
                    at += value.len();
                }
            }
        }
    }
    records
}

fn from_fields(f: &HashMap<String, String>) -> Option<Qso> {
    let get = |name: &str| f.get(name).cloned().unwrap_or_default();
    let start = Utc::parse(&get("qso_date"), &get("time_on"))?;
    Some(Qso {
        call: f.get("call")?.clone(),
        grid: get("gridsquare"),
        mode: f.get("submode").or(f.get("mode"))?.clone(),
        report_sent: get("rst_sent"),
        report_received: get("rst_rcvd"),
        start,
        end: Utc::parse(&get("qso_date_off"), &get("time_off")).unwrap_or(start),
        freq_hz: get("freq").parse::<f64>().map_or(0, |m| (m * 1e6).round() as u64),
        band: get("band"),
        my_call: get("station_callsign"),
        my_grid: get("my_gridsquare"),
        tx_power: get("tx_pwr"),
        comment: get("comment"),
        my_park: if get("my_sig") == "POTA" { get("my_sig_info") } else { String::new() },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_reads_back() {
        let file = std::env::temp_dir().join(format!("logbook-test-{}", std::process::id())).join("log.adi");
        let book = Logbook::new(file.clone());
        assert!(book.contacts().unwrap().is_empty());
        let mut q = Qso {
            call: "W9XYZ".into(),
            grid: "EN37".into(),
            mode: "FT4".into(),
            report_sent: "-11".into(),
            report_received: "+02".into(),
            start: Utc::from_unix_ms(951_782_399_000),
            end: Utc::from_unix_ms(951_782_460_000),
            freq_hz: 14_081_234,
            band: "20m".into(),
            my_call: "K1ABC".into(),
            my_grid: "FN42".into(),
            tx_power: "10".into(),
            comment: "a <b:9> c".into(),
            my_park: "US-1234".into(),
        };
        book.add(&q).unwrap();
        q.call = "N0AA".into();
        q.mode = "FT8".into();
        book.add(&q).unwrap();
        let all = book.contacts().unwrap();
        assert_eq!((all.len(), all[0].0.mode.as_str(), &all[1]), (2, "FT4", &(q.clone(), q.to_adif())));
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.matches("<eoh>").count(), 1);
        assert_eq!(adif_file(all.iter().map(|c| c.1.as_str())), text, "an export looks like the log");
        fs::remove_dir_all(file.parent().unwrap()).unwrap();
    }

    #[test]
    fn survives_damaged_files() {
        for text in ["", "<", "<call:99999999999999999999>X<eor>", "<call:50>W9XYZ<eor>", "<call:5>W9XYZ <eor>", "<eor><eor>"] {
            assert!(read_adif(text.as_bytes()).is_empty());
        }
    }
}
