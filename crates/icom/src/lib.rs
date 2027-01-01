//! Control of an Icom radio with its CI-V commands, over a network connection
//! such as the one SDR-Control offers.
//!
//! Every message is `FE FE <to> <from> <command> <data> FD`. The radio answers a
//! question with the same command and the data, and an order with FB (done) or
//! FA (refused). It may also repeat what we send, and report changes unasked.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use std::thread;

use guard::Guard;

/// Our own CI-V address, as programs usually use.
const US: u8 = 0xE0;
const DONE: u8 = 0xFB;
const REFUSED: u8 = 0xFA;
const ANSWER_TIME: Duration = Duration::from_millis(1500);

/// Time for the radio to stop transmitting.
const STOP_TIME: Duration = Duration::from_millis(2000);

const USB: u8 = 0x01;
const MODES: [(u8, &str); 9] = [
    (0x00, "LSB"),
    (USB, "USB"),
    (0x02, "AM"),
    (0x03, "CW"),
    (0x04, "RTTY"),
    (0x05, "FM"),
    (0x07, "CW-R"),
    (0x08, "RTTY-R"),
    (0x17, "DV"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadioMode {
    code: u8,
    /// Whether data mode is on, if the radio says.
    data: Option<bool>,
}

impl RadioMode {
    /// Such as "USB-D", or "USB" when data mode is off or not known.
    pub fn name(&self) -> String {
        let name = MODES.iter().find(|m| m.0 == self.code).map_or("an unknown mode", |m| m.1);
        format!("{name}{}", if self.data == Some(true) { "-D" } else { "" })
    }

    /// Right for FT8 and the like, as far as we can tell.
    pub fn suits_data(&self) -> bool {
        self.code == USB && self.data != Some(false)
    }
}

pub struct Radio {
    stream: TcpStream,
    /// The radio's CI-V address.
    address: u8,
    unread: Vec<u8>,
    /// Does not answer questions about data mode, so do not wait for it again.
    no_data_mode: bool,
    guard: Option<Guard>,
    /// We may have the radio transmitting.
    keyed: bool,
}

impl Radio {
    /// Connect, and check that the radio answers.
    pub fn connect(to: SocketAddr, address: u8) -> io::Result<Radio> {
        let mut radio = Radio::open(to, address)?;
        match radio.frequency() {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(radio.explain_silence()),
            Err(e) => Err(e),
            Ok(_) => Ok(radio),
        }
    }

    fn open(to: SocketAddr, address: u8) -> io::Result<Radio> {
        let stream = TcpStream::connect_timeout(&to, Duration::from_secs(3))
            .map_err(|e| io::Error::new(e.kind(), format!("nothing takes CI-V commands at {} port {} ({e})", to.ip(), to.port())))?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(ANSWER_TIME))?;
        Ok(Radio { stream, address, unread: Vec::new(), no_data_mode: false, guard: None, keyed: false })
    }

    /// See whether the radio answers at another address than the one we were given.
    fn explain_silence(&mut self) -> io::Error {
        let asked = self.address;
        let mut found = None;
        // 00 is for every radio. Not all answer to it, so try the usual ones too.
        for to in [0x00, 0x94, 0xB6] {
            if found.is_none() && self.send(to, &[0x19, 0x00]).is_ok() {
                let end = Instant::now() + Duration::from_millis(400);
                while let Ok(Some(f)) = self.next_frame(end) {
                    if f.to == US && f.from != US && f.from != asked {
                        found = Some(f.from);
                        break;
                    }
                }
            }
        }
        if found.is_none() && self.speaks_kenwood() {
            return io::Error::other("the CAT server there claims to be a Kenwood. Set \"Claims to be\" to IC-7300 in SDR-Control's Common Radio Interface");
        }
        let more = match found {
            Some(a) => format!("The radio there uses {a:02X}. Change it in Settings"),
            None => "Check that the radio is connected, and its CI-V address".into(),
        };
        io::Error::new(io::ErrorKind::TimedOut, format!("no answer from CI-V address {asked:02X}. {more}"))
    }

    /// SDR-Control can also pose as a Kenwood, which answers "ID;".
    fn speaks_kenwood(&mut self) -> bool {
        let mut buf = [0u8; 64];
        self.stream.write_all(b"ID;").is_ok()
            && self.stream.set_read_timeout(Some(Duration::from_millis(700))).is_ok()
            && matches!(self.stream.read(&mut buf), Ok(n) if buf[..n].starts_with(b"ID"))
    }

    pub fn frequency(&mut self) -> io::Result<u64> {
        let data = self.ask(&[0x03])?.ok_or_else(|| refused("tell its frequency"))?;
        frequency_from(&data).ok_or_else(|| strange("frequency", &data))
    }

    pub fn set_frequency(&mut self, hz: u64) -> io::Result<()> {
        let mut order = vec![0x05];
        order.extend(frequency_bytes(hz));
        self.order(&order, "change its frequency")
    }

    pub fn mode(&mut self) -> io::Result<RadioMode> {
        let answer = self.ask(&[0x04])?.ok_or_else(|| refused("tell its mode"))?;
        let code = *answer.first().ok_or_else(|| strange("mode", &answer))?;
        // Not every radio, or program standing in for one, knows this.
        let data = self.data_mode(|r| r.ask(&[0x1A, 0x06]))?.flatten();
        Ok(RadioMode { code, data: data.and_then(|d| d.first().map(|on| *on != 0)) })
    }

    /// Do something with data mode, unless this radio never answers about it.
    fn data_mode<T>(&mut self, what: impl FnOnce(&mut Radio) -> io::Result<T>) -> io::Result<Option<T>> {
        if self.no_data_mode {
            return Ok(None);
        }
        match what(self) {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                self.no_data_mode = true;
                Ok(None)
            }
            result => result.map(Some),
        }
    }

    /// Upper sideband with data mode, which FT8 and the like use. Takes the
    /// widest filter.
    pub fn set_data_mode(&mut self) -> io::Result<()> {
        self.order(&[0x06, USB, 0x01], "change to USB")?;
        // Without data mode, USB will do for receiving.
        self.data_mode(|r| r.ask_done(&[0x1A, 0x06, 0x01, 0x01])).map(|_| ())
    }

    /// Transmit power, 0 to 100.
    pub fn power(&mut self) -> io::Result<u32> {
        let data = self.ask(&[0x14, 0x0A])?.ok_or_else(|| refused("tell its power"))?;
        let level = level_from(&data).ok_or_else(|| strange("power", &data))?;
        Ok((level * 100 + 127) / 255)
    }

    pub fn set_power(&mut self, percent: u32) -> io::Result<()> {
        let level = (percent.min(100) * 255 + 50) / 100;
        let [high, low] = level_bytes(level);
        self.order(&[0x14, 0x0A, high, low], "change its power")
    }

    pub fn transmitting(&mut self) -> io::Result<bool> {
        let data = self.ask(&[0x1C, 0x00])?.ok_or_else(|| refused("tell whether it is transmitting"))?;
        data.first().map(|on| *on != 0).ok_or_else(|| strange("transmit state", &data))
    }

    /// Start transmitting, which needs a guard, or go back to receiving. The
    /// latter makes sure that the radio has stopped.
    pub fn set_transmit(&mut self, on: bool) -> io::Result<()> {
        if on {
            let guard = self.guard.as_mut().ok_or_else(|| io::Error::other("no transmit guard is running"))?;
            guard.arm()?;
            self.keyed = true; // even if the answer gets lost
            return self.key(true);
        }
        let end = Instant::now() + STOP_TIME;
        loop {
            let ordered = self.key(false);
            // What counts is whether it transmits, not what it said.
            match self.transmitting() {
                Ok(false) => break,
                Ok(true) if Instant::now() < end => thread::sleep(Duration::from_millis(30)),
                Ok(true) => return Err(io::Error::other("the radio is still transmitting")),
                Err(e) => return Err(ordered.err().unwrap_or(e)),
            }
        }
        self.keyed = false;
        if let Some(g) = &mut self.guard {
            g.disarm();
        }
        Ok(())
    }

    fn key(&mut self, on: bool) -> io::Result<()> {
        self.order(&[0x1C, 0x00, u8::from(on)], if on { "transmit" } else { "stop transmitting" })
    }

    pub fn keyed(&self) -> bool {
        self.keyed
    }

    /// Set the guard that unkeys the radio if this program fails. Without one,
    /// transmitting is refused. While transmitting, ask the radio something at
    /// least every second, or the guard takes this program for frozen.
    pub fn set_guard(&mut self, guard: Guard) {
        self.guard = Some(guard);
    }

    pub fn has_guard(&mut self) -> bool {
        self.guard.as_mut().is_some_and(Guard::is_running)
    }

    fn order(&mut self, order: &[u8], what: &str) -> io::Result<()> {
        if self.ask_done(order)? { Ok(()) } else { Err(refused(what)) }
    }

    /// Give an order. Returns whether the radio did it.
    fn ask_done(&mut self, order: &[u8]) -> io::Result<bool> {
        self.send(self.address, order)?;
        self.answer(|data| match data {
            [DONE] => Some(true),
            [REFUSED] => Some(false),
            _ => None,
        })
    }

    /// Ask a question. Returns the answer's data, or None if the radio refused.
    fn ask(&mut self, question: &[u8]) -> io::Result<Option<Vec<u8>>> {
        self.send(self.address, question)?;
        self.answer(|data| match data {
            [REFUSED] => Some(None),
            _ => data.strip_prefix(question).filter(|d| !d.is_empty()).map(|d| Some(d.to_vec())),
        })
    }

    /// Wait for a message to us that `pick` accepts.
    fn answer<T>(&mut self, pick: impl Fn(&[u8]) -> Option<T>) -> io::Result<T> {
        let end = Instant::now() + ANSWER_TIME;
        while let Some(f) = self.next_frame(end)? {
            if f.to == US
                && f.from == self.address
                && let Some(answer) = pick(&f.data)
            {
                return Ok(answer);
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "the radio does not answer"))
    }

    fn send(&mut self, to: u8, data: &[u8]) -> io::Result<()> {
        if self.keyed
            && let Some(g) = &mut self.guard
        {
            g.beat()?;
        }
        // A late answer must not be taken for the answer to this.
        let mut old = [0u8; 1024];
        self.stream.set_nonblocking(true)?;
        while matches!(self.stream.read(&mut old), Ok(1..)) {}
        self.stream.set_nonblocking(false)?;
        self.unread.clear();
        self.stream.write_all(&frame(to, US, data))
    }

    fn next_frame(&mut self, end: Instant) -> io::Result<Option<Frame>> {
        loop {
            if let Some(f) = take_frame(&mut self.unread) {
                return Ok(Some(f));
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.stream.set_read_timeout(Some(left))?;
            let mut buf = [0u8; 1024];
            match self.stream.read(&mut buf) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the radio control connection was closed")),
                Ok(n) => self.unread.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

fn refused(what: &str) -> io::Error {
    io::Error::other(format!("the radio refused to {what}"))
}

fn strange(what: &str, data: &[u8]) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the radio sent a {what} that makes no sense: {data:02X?}"))
}

#[derive(Debug, PartialEq)]
struct Frame {
    to: u8,
    from: u8,
    data: Vec<u8>,
}

fn frame(to: u8, from: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![0xFE, 0xFE, to, from];
    f.extend_from_slice(data);
    f.push(0xFD);
    f
}

/// Take the first complete message out of `bytes`, dropping anything damaged.
fn take_frame(bytes: &mut Vec<u8>) -> Option<Frame> {
    while let Some(end) = bytes.iter().position(|b| *b == 0xFD) {
        let message: Vec<u8> = bytes.drain(..=end).collect();
        let start = message.iter().rposition(|b| *b == 0xFE).map_or(0, |i| i + 1);
        if start >= 2
            && let [to, from, data @ ..] = &message[start..end]
            && !data.is_empty()
        {
            return Some(Frame { to: *to, from: *from, data: data.to_vec() });
        }
    }
    None
}

/// Two decimal digits in each byte, the last digits first.
fn frequency_bytes(hz: u64) -> [u8; 5] {
    let mut left = hz;
    std::array::from_fn(|_| {
        let pair = (left % 100) as u8;
        left /= 100;
        pair / 10 * 16 + pair % 10
    })
}

fn decimal(byte: u8) -> Option<u32> {
    let (high, low) = (byte >> 4, byte & 15);
    (high < 10 && low < 10).then(|| u32::from(high * 10 + low))
}

fn frequency_from(data: &[u8]) -> Option<u64> {
    if !(4..=6).contains(&data.len()) {
        return None;
    }
    data.iter().rev().try_fold(0, |hz, b| Some(hz * 100 + u64::from(decimal(*b)?)))
}

/// Levels are 0000 to 0255 in decimal digits, the first digits first.
fn level_bytes(level: u32) -> [u8; 2] {
    [(level / 100) as u8, (level % 100 / 10 * 16 + level % 10) as u8]
}

fn level_from(data: &[u8]) -> Option<u32> {
    let [high, low] = data else { return None };
    Some(decimal(*high)? * 100 + decimal(*low)?).filter(|l| *l <= 255)
}

pub mod simulated;
mod unkey;

pub use unkey::{run_guard, run_if_guard, start_guard, unkey};

#[cfg(test)]
mod tests {
    use super::*;
    use simulated::Simulated;

    #[test]
    fn numbers() {
        assert_eq!(frequency_bytes(14_074_000), [0x00, 0x40, 0x07, 0x14, 0x00]);
        for hz in [0, 1_840_000, 14_074_000, 50_313_000, 474_200, 1_296_174_001] {
            assert_eq!(frequency_from(&frequency_bytes(hz)), Some(hz));
        }
        assert_eq!(frequency_from(&[0xFF, 0, 0, 0, 0]), None);
        assert_eq!(level_bytes(255), [0x02, 0x55]);
        for l in 0..=255 {
            assert_eq!(level_from(&level_bytes(l)), Some(l));
        }
        assert_eq!(level_from(&[0x02, 0x56]), None);
    }

    #[test]
    fn finds_messages() {
        let mut bytes = vec![0x12, 0xFD, 0xFE, 0xFE, 0xE0, 0x94, 0xFD, 0xFE]; // damaged
        bytes.extend(frame(0xE0, 0x94, &[0xFB]));
        bytes.extend([0xFE, 0xFE, 0xE0]);
        assert_eq!(take_frame(&mut bytes), Some(Frame { to: 0xE0, from: 0x94, data: vec![0xFB] }));
        assert_eq!(take_frame(&mut bytes), None);
        bytes.extend([0x94, 0x03, 0xFD]); // the rest arrives later
        assert_eq!(take_frame(&mut bytes), Some(Frame { to: 0xE0, from: 0x94, data: vec![0x03] }));
    }

    #[test]
    fn controls_a_radio() {
        let sim = Simulated::start(0xB6);
        let mut r = Radio::connect(sim.address, 0xB6).unwrap();
        assert_eq!(r.frequency().unwrap(), 14_200_000);
        let m = r.mode().unwrap();
        assert_eq!((m.name().as_str(), m.suits_data()), ("LSB", false));
        r.set_frequency(14_074_000).unwrap();
        r.set_data_mode().unwrap();
        assert_eq!(r.frequency().unwrap(), 14_074_000);
        let m = r.mode().unwrap();
        assert_eq!((m.name().as_str(), m.suits_data()), ("USB-D", true));
        for p in 0..=100 {
            r.set_power(p).unwrap();
            assert_eq!(r.power().unwrap(), p);
        }
        assert!(r.set_transmit(true).is_err() && !sim.state().has_transmitted, "keyed without a guard");
        r.key(true).unwrap();
        assert!(r.transmitting().unwrap() && sim.state().transmitting);
        r.set_transmit(false).unwrap();
        assert!(!r.transmitting().unwrap() && !sim.state().transmitting);
    }

    #[test]
    fn copes_with_less() {
        // One that does not know data mode, and refuses power.
        let sim = Simulated::start(0x94);
        sim.state().simple = true;
        let mut r = Radio::connect(sim.address, 0x94).unwrap();
        r.set_data_mode().unwrap();
        let m = r.mode().unwrap();
        assert_eq!((m.name().as_str(), m.suits_data()), ("USB", true));
        assert!(r.power().unwrap_err().to_string().contains("refused"));
        // Or says nothing at all about data mode, and takes time only once.
        sim.state().silent = true;
        r.set_data_mode().unwrap();
        let start = Instant::now();
        assert!(r.mode().unwrap().suits_data() && start.elapsed() < ANSWER_TIME / 2);
        // The connection is still good.
        assert_eq!(r.frequency().unwrap(), 14_200_000);
    }

    #[test]
    fn explains_failures() {
        let sim = Simulated::start(0x94);
        let why = Radio::connect(sim.address, 0xB6).err().unwrap().to_string();
        assert!(why.contains("no answer from CI-V address B6") && why.contains("uses 94"), "{why}");
        let kenwood = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = kenwood.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = kenwood.accept().unwrap();
            let mut buf = [0u8; 64];
            while let Ok(n @ 1..) = s.read(&mut buf) {
                if buf[..n].ends_with(b"ID;") {
                    s.write_all(b"ID019;").unwrap();
                }
            }
        });
        let why = Radio::connect(at, 0xB6).err().unwrap().to_string();
        assert!(why.contains("claims to be a Kenwood"), "{why}");
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let why = Radio::connect(nobody, 0xB6).err().unwrap().to_string();
        assert!(why.contains("nothing takes CI-V commands at 127.0.0.1 port"), "{why}");
    }
}
