//! Reception reports for pskreporter.info, in the packet layout WSJT-X uses.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

const SERVER: &str = "report.pskreporter.info:4739";
/// The service asks programs not to report more often than this.
const SEND_EVERY: Duration = Duration::from_secs(121);
/// Report one station at most this often.
const REPEAT_AFTER: Duration = Duration::from_secs(300);
/// Resend the field descriptions this often, in case the server restarted.
const DESCRIBE_EVERY: Duration = Duration::from_secs(3600);
const MAX_WAITING: usize = 2048;
const MAX_PACKET: usize = 952;
const SENDER: u16 = 0x50E3;
const RECEIVER: u16 = 0x50E2;
const ENTERPRISE: u32 = 30351;

#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub call: String,
    pub grid: String,
    pub snr_db: i32,
    pub freq_hz: u64,
    pub mode: String,
    pub unix_s: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reporter {
    pub call: String,
    pub grid: String,
    pub program: String,
    pub antenna: String,
    pub radio: String,
}

fn text(out: &mut Vec<u8>, value: &str, limit: usize) {
    let mut end = value.len().min(limit);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    out.push(end as u8);
    out.extend(&value.as_bytes()[..end]);
}

/// Pad to a multiple of four bytes and fill in the length field.
fn finish(mut set: Vec<u8>) -> Vec<u8> {
    set.resize(set.len().next_multiple_of(4), 0);
    let len = set.len() as u16;
    set[2..4].copy_from_slice(&len.to_be_bytes());
    set
}

fn words(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn descriptions() -> Vec<u8> {
    let field = |out: &mut Vec<u8>, id: u16, len: u16| {
        out.extend(words(&[0x8000 + id, len]));
        out.extend(ENTERPRISE.to_be_bytes());
    };
    const VARIABLE: u16 = 0xFFFF;
    let mut sender = words(&[2, 0, SENDER, 7]);
    for (id, len) in [(1, VARIABLE), (5, 5), (6, 1), (10, VARIABLE), (3, VARIABLE), (11, 1)] {
        field(&mut sender, id, len);
    }
    sender.extend(words(&[150, 4])); // time in seconds
    let mut receiver = words(&[3, 0, RECEIVER, 5, 1]);
    for id in [2, 4, 8, 9, 13] {
        field(&mut receiver, id, VARIABLE);
    }
    [finish(sender), finish(receiver)].concat()
}

fn receiver_set(r: &Reporter) -> Vec<u8> {
    let mut out = words(&[RECEIVER, 0]);
    for (value, limit) in [(&r.call, 32), (&r.grid, 16), (&r.program, 80), (&r.antenna, 128), (&r.radio, 128)] {
        text(&mut out, value, limit);
    }
    finish(out)
}

fn record(s: &Spot) -> Vec<u8> {
    let mut out = Vec::new();
    text(&mut out, &s.call, 32);
    out.extend(&s.freq_hz.to_be_bytes()[3..]);
    out.push(s.snr_db.clamp(-128, 127) as i8 as u8);
    text(&mut out, &s.mode, 16);
    text(&mut out, &s.grid, 16);
    out.push(1); // decoded automatically
    out.extend(s.unix_s.to_be_bytes());
    out
}

/// Build packets, each with the number of spots it holds.
fn packets(r: &Reporter, spots: &[Spot], describe: bool, mut sequence: u32, id: u32, now: u32) -> Vec<(Vec<u8>, u32)> {
    let mut base = if describe { descriptions() } else { Vec::new() };
    base.extend(receiver_set(r));
    let mut out = Vec::new();
    let mut close = |base: &[u8], records: &[u8], count: u32| {
        let mut p = words(&[10, 0]);
        for v in [now, sequence, id] {
            p.extend(v.to_be_bytes());
        }
        p.extend(base);
        if count > 0 {
            p.extend(finish([&words(&[SENDER, 0])[..], records].concat()));
        }
        out.push((finish(p), count));
        sequence = sequence.wrapping_add(count);
    };
    let (mut records, mut count) = (Vec::new(), 0);
    for s in spots {
        let next = record(s);
        let size = 16 + base.len() + (4 + records.len() + next.len()).next_multiple_of(4);
        if count > 0 && size > MAX_PACKET {
            close(&base, &records, count);
            base = receiver_set(r);
            records.clear();
            count = 0;
        }
        records.extend(next);
        count += 1;
    }
    close(&base, &records, count);
    out
}

/// Collects spots and sends them in batches. Sending blocks briefly for the
/// address lookup, so use it away from the screen and radio threads.
pub struct PskReporter {
    waiting: Vec<Spot>,
    /// When each station was last reported, by callsign.
    recent: HashMap<String, Instant>,
    last_send: Instant,
    last_describe: Option<Instant>,
    describe_left: u8,
    sequence: u32,
    id: u32,
    socket: Option<UdpSocket>,
}

impl Default for PskReporter {
    fn default() -> Self {
        PskReporter {
            waiting: Vec::new(),
            recent: HashMap::new(),
            last_send: Instant::now(),
            last_describe: None,
            describe_left: 0,
            sequence: 0,
            id: RandomState::new().hash_one(std::process::id()) as u32,
            socket: None,
        }
    }
}

impl PskReporter {
    pub fn add(&mut self, spot: Spot) {
        let now = Instant::now();
        self.recent.retain(|_, t| now - *t < REPEAT_AFTER);
        // Openings above 49 MHz are short, so WSJT-X reports every decode there.
        if (spot.freq_hz <= 49_000_000 && self.recent.contains_key(&spot.call)) || self.waiting.len() >= MAX_WAITING {
            return;
        }
        self.recent.insert(spot.call.clone(), now);
        self.waiting.push(spot);
    }

    /// Forget spots that have not been sent.
    pub fn clear(&mut self) {
        self.waiting.clear();
        self.recent.clear();
    }

    /// Send if it is time to. Returns the number of spots sent.
    pub fn tick(&mut self, reporter: &Reporter, unix_s: u32) -> io::Result<usize> {
        if self.waiting.is_empty() || self.last_send.elapsed() < SEND_EVERY {
            return Ok(0);
        }
        self.last_send = Instant::now();
        if self.last_describe.is_none_or(|t| t.elapsed() > DESCRIBE_EVERY) {
            self.last_describe = Some(Instant::now());
            self.describe_left = 3;
        }
        if self.socket.is_none() {
            let s = UdpSocket::bind(("0.0.0.0", 0))?;
            s.connect(SERVER)?;
            self.socket = Some(s);
        }
        let list = packets(reporter, &self.waiting, self.describe_left > 0, self.sequence, self.id, unix_s);
        self.describe_left = self.describe_left.saturating_sub(1);
        for (packet, count) in list {
            if let Err(e) = self.socket.as_ref().expect("opened above").send(&packet) {
                self.socket = None; // look the address up again next time
                return Err(e);
            }
            self.sequence = self.sequence.wrapping_add(count);
        }
        let sent = self.waiting.len();
        self.waiting.clear();
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compared with WSJT-X's own packet builder; see tests/pskreporter.
    #[test]
    fn matches_wsjtx() {
        let r = Reporter {
            call: "K1ABC".into(),
            grid: "FN42".into(),
            program: "Workstation 0.1.0".into(),
            antenna: String::new(),
            radio: "FlexRadio".into(),
        };
        let spots: Vec<Spot> = (0..60)
            .map(|i| Spot {
                call: format!("W{}XYZ", i % 10),
                grid: if i % 3 == 0 { String::new() } else { "EN37".into() },
                snr_db: i - 25,
                freq_hz: 14_074_000 + i as u64 * 40,
                mode: "FT8".into(),
                unix_s: 1_798_675_200 + i as u32,
            })
            .collect();
        let mut got = String::new();
        for (spots, describe) in [(&spots[..], true), (&spots[..1], false), (&[][..], true)] {
            for (p, count) in packets(&r, spots, describe, 7, 0x1234_5678, 1_798_675_300) {
                assert!(p.len() <= MAX_PACKET);
                got += &format!("{count} ");
                p.iter().for_each(|b| got += &format!("{b:02x}"));
                got += "\n";
            }
        }
        assert_eq!(got, include_str!("../tests/pskreporter/expected.txt"));
    }

    #[test]
    fn reports_a_station_once() {
        let mut p = PskReporter::default();
        let spot = |freq_hz| Spot { call: "K1ABC".into(), grid: String::new(), snr_db: 0, freq_hz, mode: "FT8".into(), unix_s: 0 };
        p.add(spot(14_075_000));
        p.add(spot(14_075_500));
        assert_eq!(p.waiting.len(), 1);
        p.add(spot(50_314_000));
        assert_eq!(p.waiting.len(), 2);
    }
}
