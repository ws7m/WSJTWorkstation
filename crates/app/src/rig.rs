//! Transmitting, for each kind of radio.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use flex::{DAX_RATE, FRAMES_PER_PACKET, Radio, audio_packet};
use qso::Signal;

use crate::transmit::{self, Pace, Sending};

/// Time for a Flex to report why it stopped transmitting.
const REASON_WAIT: Duration = Duration::from_millis(300);
/// Time for a radio to start transmitting. What an Icom says arrives later.
const START_TIME: Duration = Duration::from_secs(1);
const ICOM_START_TIME: Duration = Duration::from_secs(2);
/// How often to ask an Icom whether it transmits.
const ASK_EVERY: Duration = Duration::from_millis(250);

/// How a transmission is going.
pub enum Progress {
    Good,
    /// Not transmitting, and not yet known why.
    Unclear,
    /// A tuner or amplifier prevented it, which often passes.
    Blocked(String),
    Failed(String),
}

/// What sending needs from a radio.
pub trait Rig {
    /// We may have the radio transmitting.
    fn keyed(&self) -> bool;
    fn set_transmit(&mut self, on: bool) -> io::Result<()>;
    /// Whether everything that takes time was done by `prepare`.
    fn prepared(&self) -> bool;
    fn prepare(&mut self) -> io::Result<()>;
    /// Give transmit audio back to other programs.
    fn release(&mut self) -> io::Result<()>;
    /// Why the radio cannot transmit at the moment, if so. A tuner or amplifier
    /// can hold it back for a while.
    fn not_ready(&self) -> Option<String>;
    /// Why these signals must not be sent, if so.
    fn refusal(&mut self, signals: &[Signal]) -> io::Result<Option<String>>;
    /// Sample rate of transmit audio.
    fn rate(&self) -> u32;
    /// Start sending. The radio must be keyed.
    fn send(&mut self, signal: Vec<f32>, wait_ms: i64) -> io::Result<Sending>;
    fn progress(&mut self, tx: &mut Sending) -> io::Result<Progress>;
}

pub struct FlexRig<'a> {
    pub radio: &'a mut Radio,
    slice: u32,
    tx_stream: Option<u32>,
    /// Since when the radio has not been transmitting though it should.
    quiet_since: Option<Instant>,
    /// The reason the radio gave for not transmitting, before this transmission.
    old_reason: String,
}

impl FlexRig<'_> {
    pub fn new(radio: &mut Radio, slice: u32) -> FlexRig<'_> {
        FlexRig { radio, slice, tx_stream: None, quiet_since: None, old_reason: String::new() }
    }

    fn interlock(&self, name: &str) -> &str {
        self.radio.state.interlock.get(name).map_or("", String::as_str)
    }

    /// Where the radio's transmit filter ends.
    pub fn highest_hz(&self) -> Option<u32> {
        self.radio.state.transmit.get("hi")?.parse().ok()
    }
}

impl Rig for FlexRig<'_> {
    fn keyed(&self) -> bool {
        self.radio.keyed()
    }

    fn set_transmit(&mut self, on: bool) -> io::Result<()> {
        if on {
            self.quiet_since = None;
            self.old_reason = self.interlock("reason").to_string();
        }
        self.radio.set_transmit(on)
    }

    fn prepared(&self) -> bool {
        self.tx_stream.is_some()
    }

    fn prepare(&mut self) -> io::Result<()> {
        let radio = &mut *self.radio;
        if !radio.has_guard() {
            #[cfg(not(test))]
            let guard = flex::start_guard(radio.address())?;
            #[cfg(test)]
            let guard = crate::simulation::guard(radio.address().to_string())?;
            radio.set_guard(guard);
        }
        if radio.state.transmit.get("dax").is_none_or(|d| d != "1") {
            radio.set_transmit_option("dax", "1")?;
        }
        if let Some(id) = self.tx_stream.filter(|id| !radio.transmit_audio_selected(*id)) {
            radio.end_stream(id)?;
            self.tx_stream = None;
        }
        if self.tx_stream.is_none() {
            self.tx_stream = Some(radio.start_transmit_audio()?);
        }
        Ok(())
    }

    fn release(&mut self) -> io::Result<()> {
        self.tx_stream.take().map_or(Ok(()), |id| self.radio.end_stream(id).map(drop))
    }

    fn not_ready(&self) -> Option<String> {
        let ready = matches!(self.interlock("state"), "READY" | "RECEIVE");
        let reason = Some(self.interlock("reason")).filter(|r| !r.is_empty()).unwrap_or("no reason given");
        (!ready).then(|| format!("the radio is not ready ({reason})"))
    }

    fn refusal(&mut self, signals: &[Signal]) -> io::Result<Option<String>> {
        let s = &self.radio.state.slices[&self.slice];
        if s.get("mode") != "DIGU" {
            return Ok(Some("the radio is not in DIGU".into()));
        }
        if !s.is_on("tx") {
            return Ok(Some("another slice is selected for transmitting".into()));
        }
        if let Some(why) = self.not_ready() {
            return Ok(Some(why));
        }
        let highest = self.highest_hz().filter(|h| signals.iter().any(|s| s.freq_hz + 100 > *h));
        Ok(highest.map(|h| format!("the radio's transmit filter ends at {h} Hz; choose a lower transmit frequency")))
    }

    fn rate(&self) -> u32 {
        DAX_RATE
    }

    fn send(&mut self, signal: Vec<f32>, wait_ms: i64) -> io::Result<Sending> {
        let socket = self.radio.audio_socket()?;
        let stream = self.tx_stream.ok_or_else(|| io::Error::other("there is no transmit audio stream"))?;
        let pace = Pace { rate: DAX_RATE, chunk: FRAMES_PER_PACKET, lead: Duration::from_millis(40), tail: Duration::from_millis(60) };
        let mut n = 0u8;
        Ok(transmit::send(pace, signal, wait_ms, move |samples| {
            socket.send(&audio_packet(stream, n, samples))?;
            n = (n + 1) % 16;
            Ok(())
        }))
    }

    fn progress(&mut self, tx: &mut Sending) -> io::Result<Progress> {
        // The reason is such as "AMP:TG" for a tuner or "AMP:PG-XL" for an
        // amplifier. The radio may already be ready again when it says so.
        let (state, reason) = (self.interlock("state"), self.interlock("reason"));
        tx.confirmed |= state == "TRANSMITTING";
        let amplifier = reason.starts_with("AMP:");
        if !tx.confirmed && tx.began.elapsed() > START_TIME {
            let why = format!("The radio did not transmit ({reason}, {state})");
            return Ok(if state == "NOT_READY" || amplifier { Progress::Blocked(why) } else { Progress::Failed(why) });
        }
        if tx.confirmed && state != "TRANSMITTING" && !tx.done() {
            // The radio goes on showing an old reason, which explains nothing.
            if state == "NOT_READY" || (amplifier && reason != self.old_reason) {
                return Ok(Progress::Blocked(format!("The radio stopped transmitting ({reason})")));
            }
            // Otherwise someone may have stopped it at the radio, so stay off.
            if self.quiet_since.get_or_insert_with(Instant::now).elapsed() > REASON_WAIT {
                return Ok(Progress::Failed("The radio stopped transmitting".into()));
            }
            return Ok(Progress::Unclear);
        }
        self.quiet_since = None;
        Ok(Progress::Good)
    }
}

pub struct IcomRig {
    pub radio: icom::Radio,
    address: SocketAddr,
    civ: u8,
    output: Arc<Mutex<sound::Output>>,
    rate: u32,
    asked: Instant,
}

impl IcomRig {
    pub fn new(radio: icom::Radio, address: SocketAddr, civ: u8, output: sound::Output) -> IcomRig {
        IcomRig { radio, address, civ, rate: output.rate, output: Arc::new(Mutex::new(output)), asked: Instant::now() }
    }

    fn output(&self) -> std::sync::MutexGuard<'_, sound::Output> {
        self.output.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Rig for IcomRig {
    fn keyed(&self) -> bool {
        self.radio.keyed()
    }

    fn set_transmit(&mut self, on: bool) -> io::Result<()> {
        if on {
            self.asked = Instant::now();
            return self
                .radio
                .set_transmit(true)
                .map_err(|e| io::Error::new(e.kind(), format!("{e}. SDR-Control's Common Radio Interface must let programs transmit")));
        }
        self.output().stop();
        self.radio.set_transmit(false)
    }

    fn prepared(&self) -> bool {
        // The sound device is open all the time, and nothing else takes long.
        false
    }

    fn prepare(&mut self) -> io::Result<()> {
        if !self.radio.has_guard() {
            #[cfg(not(test))]
            let guard = icom::start_guard(self.address, self.civ)?;
            #[cfg(test)]
            let guard = crate::simulation::guard(format!("{} {}", self.address, self.civ))?;
            self.radio.set_guard(guard);
        }
        Ok(())
    }

    fn release(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn not_ready(&self) -> Option<String> {
        None // it does not say
    }

    fn refusal(&mut self, _: &[Signal]) -> io::Result<Option<String>> {
        let mode = self.radio.mode()?;
        if !mode.suits_data() {
            return Ok(Some(format!("the radio is in {}, not USB-D", mode.name())));
        }
        Ok(self.radio.transmitting()?.then(|| "the radio is already transmitting".into()))
    }

    fn rate(&self) -> u32 {
        self.rate
    }

    fn send(&mut self, signal: Vec<f32>, wait_ms: i64) -> io::Result<Sending> {
        // The sound passes through other programs, so leave them time to finish.
        let pace = Pace { rate: self.rate, chunk: self.rate as usize / 100, lead: Duration::from_millis(100), tail: Duration::from_millis(300) };
        let output = self.output.clone();
        Ok(transmit::send(pace, signal, wait_ms, move |samples| {
            output.lock().unwrap_or_else(PoisonError::into_inner).play(samples);
            Ok(())
        }))
    }

    fn progress(&mut self, tx: &mut Sending) -> io::Result<Progress> {
        if self.output().waiting() > self.rate as usize / 2 {
            return Ok(Progress::Failed("The transmit audio device stopped".into()));
        }
        if self.asked.elapsed() < ASK_EVERY || tx.done() {
            return Ok(Progress::Good);
        }
        self.asked = Instant::now();
        let on = self.radio.transmitting()?;
        let was = tx.confirmed;
        tx.confirmed |= on;
        Ok(match (on, was) {
            (true, _) => Progress::Good,
            (false, true) => Progress::Failed("The radio stopped transmitting".into()),
            (false, false) if tx.began.elapsed() > ICOM_START_TIME => Progress::Failed("The radio did not transmit".into()),
            (false, false) => Progress::Good,
        })
    }
}
