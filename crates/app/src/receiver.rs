//! Background work: the radio connection, audio, decoding, transmitting,
//! logging and spotting. Everything that must happen on time is here, because
//! the screen may stop updating while its window is hidden.

use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io, thread};

use flex::{AudioSocket, FRAMES_PER_PACKET, Halver, Radio, parse_audio, parse_meters};
use logging::{Broadcaster, Database, Logbook, PORT, PskReporter, Qso, Reporter, Spot, Utc};
use modem::{Decode, DecodeRequest, Helper, Mode};
use qso::{Engine, Finished, Heard, Signal, Status};

use crate::bands::band_of;

use crate::period::{Job, Periods};
use crate::rig::{FlexRig, IcomRig, Progress, Rig};
use crate::settings::{RadioKind, Settings, valid_call, valid_grid};
use crate::spectrum::{MAX_HZ, Spectrum};
use crate::transmit::{self, Sending};

/// Stop if SWR stays above this.
const MAX_SWR: f32 = 3.0;
/// How long to wait for the decoder's last pass before transmitting.
const DECODE_WAIT_MS: u64 = 900;

/// The radio takes a moment to send receive audio again after transmitting.
const SETTLE_MS: u64 = 250;

/// Turns to wait, one after another, for a radio that is not ready.
const MAX_WAITS: u32 = 10;
/// Transmissions in a row that a tuner or amplifier may prevent.
const MAX_BLOCKED: u32 = 3;
/// Where an Icom's transmit filter usually ends in data mode. It does not say.
const ICOM_FILTER_HZ: u32 = 2700;

/// Stations worked on the band this recently need not be worked again.
const WORKED_MS: u64 = 8 * 3_600_000;

fn recently() -> Utc {
    Utc::from_unix_ms(now_ms().saturating_sub(WORKED_MS) as i64)
}

/// Choices made on the screen.
#[derive(Clone, Debug)]
pub struct Controls {
    pub settings: Settings,
    /// Audio frequencies in Hz.
    pub rx_hz: u32,
    pub tx_hz: u32,
}

/// What the screen asks for.
pub enum Command {
    Configure(Controls),
    /// Connect to the radio in the settings, and reconnect if it is lost.
    Connect,
    /// Stop transmitting, and leave the radio until asked to connect.
    Disconnect,
    /// Move the radio to this dial frequency.
    Tune(u64),
    /// Set transmit power, 0 to 100.
    Power(u32),
    /// Call CQ in the first (even) or second (odd) periods. `tag` follows CQ,
    /// as in "CQ POTA"; it may be empty.
    CallCq { first: bool, tag: &'static str },
    /// Work every station calling CQ that was not worked recently, or stop that.
    AutoAnswer(bool),
    /// The same for stations calling CQ POTA.
    AutoPota(bool),
    /// Reply to a decoded message from the period starting at `start_ms`.
    Answer { start_ms: u64, heard: Heard },
    /// Work all these stations, given as in `Answer`, along with any others.
    Work(Vec<(u64, Heard)>),
    /// Go on with the current contacts.
    Resume,
    Stop,
    /// Log a contact in progress, by callsign.
    LogNow(String),
    /// Stop working one station.
    Drop(String),
    /// Send a logged contact to the logging program again.
    Resend(Box<Qso>),
}

/// What the screen is told.
pub enum Event {
    /// We were asked to connect, and have begun.
    Connecting,
    Connected { radio: String },
    /// The radio was lost or not found. We are trying again.
    Lost { why: String },
    /// Not connected, and not trying.
    Disconnected,
    /// `needs` is the mode the radio should be in, if it is in another.
    Dial { hz: u64, radio_mode: String, needs: Option<&'static str> },
    /// One waterfall row.
    Row(Vec<f32>),
    Decodes { start_ms: u64, dial_hz: u64, mode: Mode, last_pass: bool, list: Vec<Decode> },
    /// The Flex gave us an ID to use next time.
    FlexClient(String),
    Problem(String),
    /// A fault switched transmitting off, and why. It is also sent as a problem.
    TransmitOff(String),
    Spotted(usize),
    Qso(Status),
    /// A transmission of these signals started, or ended if there are none.
    Sending(Vec<Signal>),
    /// Transmit power setting of the radio.
    Power(u32),
    Meters { watts: f32, swr: f32 },
    /// The contacts of the last 8 hours, oldest first.
    Log(Vec<Qso>),
    /// A contact was just logged.
    Logged(Box<Qso>),
}

/// What the radio's packets hold.
enum Packet {
    Audio(u64, Vec<f32>),
    Meters(Vec<(u16, f32)>),
    Other,
}

/// Decoded messages for the QSO engine.
struct Decoded {
    start_ms: u64,
    mode: Mode,
    last_pass: bool,
    list: Vec<Heard>,
}

/// Sends events and wakes the screen.
#[derive(Clone)]
struct Out(Sender<Event>, eframe::egui::Context, Arc<Mutex<Messages>>);

impl Out {
    fn send(&self, e: Event) {
        match &e {
            Event::Problem(text) => self.note(text),
            Event::TransmitOff(why) => self.note(&format!("Transmitting was switched off: {why}")),
            Event::Lost { why } => self.note(&format!("No radio: {why}")),
            Event::Disconnected => self.note("Disconnected"),
            Event::Connected { radio } => self.note(&format!("Connected: {radio}")),
            _ => {}
        }
        let _ = self.0.send(e); // fails only while the program is closing
        self.1.request_repaint();
    }
}

impl Out {
    fn note(&self, text: &str) {
        if let Ok(mut m) = self.2.lock() {
            m.add(text);
        }
    }
}

/// A file of what we told the operator and when, to look into problems later.
struct Messages {
    file: PathBuf,
    last: String,
}

impl Messages {
    fn new(file: PathBuf) -> Messages {
        if fs::metadata(&file).is_ok_and(|m| m.len() > 1_000_000) {
            let _ = fs::rename(&file, file.with_extension("old.txt"));
        }
        Messages { file, last: String::new() }
    }

    fn add(&mut self, text: &str) {
        if text == self.last {
            return; // such as while looking for a radio
        }
        self.last = text.into();
        let now = Utc::from_unix_ms(now_ms() as i64);
        let (d, t) = (now.date(), now.time());
        let line = format!("{}-{}-{} {}:{}:{} {text}\n", &d[..4], &d[4..6], &d[6..], &t[..2], &t[2..4], &t[4..]);
        // Only a help for later, so a failure must not disturb anything.
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&self.file) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

struct DecodeJob {
    job: Job,
    controls: Controls,
    his_call: String,
    progress: u8,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Handle to the background work.
pub struct Background {
    commands: Option<Sender<Command>>,
    pub events: Receiver<Event>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Background {
    pub fn send(&self, c: Command) {
        if let Some(tx) = &self.commands {
            let _ = tx.send(c); // fails only while closing
        }
    }
}

impl Drop for Background {
    /// Wait for the radio thread, which unkeys the radio before it ends.
    fn drop(&mut self) {
        self.commands = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `simulated` gives the command address and audio port of a simulated radio.
pub fn start(
    ctx: eframe::egui::Context,
    controls: Controls,
    log_file: PathBuf,
    simulated: Option<(SocketAddr, u16)>,
) -> Background {
    let (command_tx, commands) = mpsc::channel();
    let (event_tx, events) = mpsc::channel();
    let (jobs, job_rx) = mpsc::channel();
    let (decoded_tx, decoded) = mpsc::channel();
    let messages = Messages::new(log_file.with_file_name("messages.txt"));
    let out = Out(event_tx, ctx, Arc::new(Mutex::new(messages)));
    let decode_out = out.clone();
    let work = work_folder(&log_file);
    let encoder_work = work.join("encoder");
    thread::spawn(move || decode_jobs(&job_rx, &decode_out, &decoded_tx, &work));
    let thread = thread::spawn(move || {
        let logbook = Logbook::new(log_file.clone());
        let database = match Database::open(&log_file.with_extension("sqlite"), &logbook) {
            Ok((db, copied)) => {
                if let Some(n) = copied.filter(|n| *n > 0) {
                    out.send(Event::Problem(format!("Copied {n} contacts from log.adi to the new log database")));
                }
                Some(db)
            }
            Err(e) => {
                out.send(Event::Problem(format!("Cannot open the log database, log.sqlite: {e}")));
                None
            }
        };
        let mut link = Link {
            commands,
            jobs,
            decoded,
            engine: Engine::new(u64::from(controls.settings.mode.period_ms())),
            out,
            controls,
            wanted: false,
            tune: None,
            power: None,
            logbook,
            database,
            unsaved: Vec::new(),
            listed: Vec::new(),
            list_again: Instant::now(),
            udp: None,
            udp_address: String::new(),
            heartbeat: Instant::now(),
            simulated,
            shown: Status::default(),
            encoder: None,
            encoder_work,
            sending: None,
            hearing_from: 0,
            waits: 0,
            blocked: 0,
            considered: 0,
            final_pass: 0,
            watts: 0.0,
            swr: 1.0,
            high_swr: None,
            left_keyed: None,
            dial_hz: 0,
        };
        link.update_log();
        // Connect when asked to, or if we may have left the radio transmitting.
        while link.wait_until_wanted().is_some() {
            let result = link.run();
            if let Err(e) = &result
                && link.engine.enabled()
                && link.wanted
            {
                link.out.send(Event::TransmitOff(format!("lost the radio: {e}")));
            }
            link.engine.stop();
            link.show_status();
            match result {
                Ok(End::Closing) => return,
                Ok(End::Unwanted) => link.out.send(Event::Disconnected),
                Err(e) => {
                    link.out.send(if link.wanted { Event::Lost { why: e.to_string() } } else { Event::Disconnected });
                    // Get back quickly if we may have left the radio transmitting.
                    let retry = Instant::now() + Duration::from_secs(3);
                    loop {
                        let wanted = link.wanted;
                        if link.idle().is_none() {
                            return;
                        }
                        if wanted && !link.wanted {
                            link.out.send(Event::Disconnected);
                        }
                        if !link.wanted || link.left_keyed.is_some() || Instant::now() > retry {
                            break;
                        }
                    }
                }
            }
        }
    });
    Background { commands: Some(command_tx), events, thread: Some(thread) }
}

/// Why a connection ended, apart from faults.
enum End {
    /// The screen has closed.
    Closing,
    /// The operator disconnected, or chose another radio.
    Unwanted,
}

struct Link {
    commands: Receiver<Command>,
    jobs: Sender<DecodeJob>,
    decoded: Receiver<Decoded>,
    out: Out,
    controls: Controls,
    /// The operator wants to be connected.
    wanted: bool,
    tune: Option<u64>,
    power: Option<u32>,
    engine: Engine,
    logbook: Logbook,
    /// The same contacts, for finding recent ones. None if it cannot be used.
    database: Option<Database>,
    /// Contacts that could not be added to the database yet, with their POTA sessions.
    unsaved: Vec<(Qso, Option<i64>)>,
    /// Last list of contacts sent to the screen, and when to look again.
    listed: Vec<Qso>,
    list_again: Instant,
    udp: Option<Broadcaster>,
    udp_address: String,
    heartbeat: Instant,
    simulated: Option<(SocketAddr, u16)>,
    /// Last status sent to the screen.
    shown: Status,
    encoder: Option<Helper>,
    encoder_work: PathBuf,
    sending: Option<Sending>,
    /// Audio from before this time is from while we transmitted.
    hearing_from: u64,
    /// Turns in a row missed because the radio was not ready.
    waits: u32,
    /// Transmissions in a row that the tuner or amplifier prevented.
    blocked: u32,
    /// Period for which we have already decided what to send.
    considered: u64,
    /// Latest period whose decoding is complete.
    final_pass: u64,
    watts: f32,
    swr: f32,
    high_swr: Option<Instant>,
    /// The connection to this radio was lost while transmitting.
    left_keyed: Option<LeftKeyed>,
    dial_hz: u64,
}

/// A radio that we may have left transmitting.
#[derive(Clone, Copy)]
enum LeftKeyed {
    Flex,
    Icom(SocketAddr, u8),
}

impl Link {
    fn mode(&self) -> Mode {
        self.controls.settings.mode
    }

    fn period_ms(&self) -> u64 {
        u64::from(self.mode().period_ms())
    }

    /// Wait for the operator to press Connect. Returns None when the screen has closed.
    fn wait_until_wanted(&mut self) -> Option<()> {
        while !self.wanted && self.left_keyed.is_none() {
            self.idle()?;
        }
        Some(())
    }

    /// Spend a moment without a radio. Returns None when the screen has closed.
    fn idle(&mut self) -> Option<()> {
        self.read_commands()?;
        // Do not act on old clicks after connecting.
        (self.tune, self.power) = (None, None);
        self.engine.stop();
        self.check_logger();
        if self.list_again <= Instant::now() {
            self.update_log(); // contacts grow old
        }
        thread::sleep(Duration::from_millis(50));
        Some(())
    }

    /// Returns None when the screen has closed.
    fn read_commands(&mut self) -> Option<()> {
        loop {
            let now = now_ms();
            let result = match self.commands.try_recv() {
                Ok(Command::Configure(c)) => {
                    if self.wanted && c.settings.connection() != self.controls.settings.connection() {
                        self.wanted = false;
                        self.out.send(Event::Problem("The radio settings changed. Press Connect to use them".into()));
                    }
                    self.controls = c;
                    let s = &self.controls.settings;
                    let ok = valid_call(&s.call) && valid_grid(&s.grid);
                    let (call, grid) = if ok { (s.call.as_str(), s.grid.as_str()) } else { ("", "") };
                    self.engine.configure(call, grid, u64::from(s.mode.period_ms()));
                    Ok(())
                }
                Ok(Command::Connect) => {
                    let s = &self.controls.settings;
                    let missing = if s.radio == RadioKind::Icom { s.icom().err() } else { None };
                    if let Some(why) = missing {
                        self.out.send(Event::Problem(why));
                    } else if !self.wanted {
                        self.wanted = true;
                        self.out.send(Event::Connecting);
                    }
                    Ok(())
                }
                Ok(Command::Disconnect) => {
                    self.wanted = false;
                    self.engine.stop();
                    Ok(())
                }
                Ok(Command::Tune(hz)) => {
                    self.engine.clear(); // never transmit on the new band unasked
                    self.tune = Some(hz);
                    Ok(())
                }
                Ok(Command::Power(p)) => {
                    self.power = Some(p.min(100));
                    Ok(())
                }
                Ok(Command::CallCq { first, tag }) => self.engine.call_cq(first, tag, now),
                Ok(Command::AutoAnswer(on)) => self.engine.set_auto(on, now).map(|events| self.handle(events)),
                Ok(Command::AutoPota(on)) => self.engine.set_pota(on, now).map(|events| self.handle(events)),
                Ok(Command::Answer { start_ms, heard }) => self.engine.answer(start_ms / self.period_ms(), &heard, now),
                Ok(Command::Work(list)) => {
                    let period_ms = self.period_ms();
                    let list: Vec<_> = list.into_iter().map(|(start_ms, h)| (start_ms / period_ms, h)).collect();
                    self.engine.work(&list, now)
                }
                Ok(Command::Drop(call)) => {
                    let events = self.engine.drop_station(&call);
                    self.handle(events);
                    Ok(())
                }
                Ok(Command::Resume) => self.engine.resume(now),
                Ok(Command::Stop) => {
                    self.engine.stop();
                    Ok(())
                }
                Ok(Command::LogNow(call)) => {
                    match self.engine.log_now(&call, now) {
                        Some(f) => self.log(&f),
                        None => self.out.send(Event::Problem("That contact is already logged".into())),
                    }
                    Ok(())
                }
                Ok(Command::Resend(q)) => {
                    if self.send_to_logger(&q) {
                        self.out.send(Event::Problem(format!("Sent {} to {}", q.call, self.udp_address)));
                    }
                    Ok(())
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return None,
            };
            if let Err(why) = result {
                self.out.send(Event::Problem(why));
            }
        }
        self.show_status();
        Some(())
    }

    fn show_status(&mut self) {
        let status = self.engine.status();
        if status != self.shown {
            self.shown = status.clone();
            self.out.send(Event::Qso(status));
        }
    }

    fn handle(&mut self, events: Vec<qso::Event>) {
        for e in events {
            match e {
                qso::Event::Log(f) => self.log(&f),
                qso::Event::Stopped(why) | qso::Event::Note(why) => self.out.send(Event::Problem(why)),
            }
        }
    }

    fn log(&mut self, f: &Finished) {
        let report = |r: Option<i32>| r.map_or(String::new(), |n| format!("{n:+03}"));
        let s = &self.controls.settings;
        let freq_hz = self.dial_hz + u64::from(f.tx_hz);
        let q = Qso {
            call: f.call.clone(),
            grid: f.grid.clone(),
            mode: s.mode.name().into(),
            report_sent: report(f.report_sent),
            report_received: report(f.report_received),
            start: Utc::from_unix_ms(f.start_ms as i64),
            end: Utc::from_unix_ms(f.end_ms as i64),
            freq_hz,
            band: band_of(self.dial_hz).unwrap_or("").into(),
            my_call: s.call.clone(),
            my_grid: s.grid.clone(),
            tx_power: String::new(),
            comment: String::new(),
            my_park: s.park.clone(),
        };
        let saved = self.logbook.add(&q);
        let session = s.session().filter(|_| !s.park.is_empty());
        self.unsaved.push((q.clone(), session));
        // Before sending, so that a failure to send is what stays on the screen.
        self.out.send(Event::Logged(Box::new(q.clone())));
        self.update_log();
        self.send_to_logger(&q);
        if let Err(e) = saved {
            self.out.send(Event::Problem(format!("{} IS NOT IN THE LOG FILE: {e}", q.call)));
        }
    }

    /// Add new contacts to the database, and show those of the last 8 hours.
    fn update_log(&mut self) {
        self.list_again = Instant::now() + Duration::from_secs(30);
        let Some(db) = &self.database else { return };
        let mut problem = None;
        self.unsaved.retain(|(q, session)| match db.add(q, *session) {
            Ok(()) => false,
            Err(e) => {
                problem = Some(format!("{} is not in the log database yet: {e}", q.call));
                true
            }
        });
        match db.since(recently()) {
            Ok(list) if list != self.listed => {
                self.listed.clone_from(&list);
                self.out.send(Event::Log(list));
            }
            Ok(_) => {}
            Err(e) => problem = Some(format!("Cannot read the log database: {e}")),
        }
        if let Some(p) = problem {
            self.out.send(Event::Problem(p));
        }
    }

    /// The stations worked on this band in the last 8 hours.
    fn worked(&self) -> io::Result<HashSet<String>> {
        let band = band_of(self.dial_hz).unwrap_or("");
        let db = self.database.as_ref().ok_or_else(|| io::Error::other("it could not be opened"))?;
        let mut worked = db.worked_since(band, recently())?;
        worked.extend(self.unsaved.iter().filter(|(q, _)| q.band == band).map(|(q, _)| q.call.clone()));
        Ok(worked)
    }

    /// Open the socket for the logging program again if its address changed.
    fn check_logger(&mut self) {
        let address = &self.controls.settings.log_address;
        if *address != self.udp_address {
            self.udp_address = address.clone();
            // "address" or "address:port"
            let target = address.parse().ok().or_else(|| Some(SocketAddr::new(address.parse().ok()?, PORT)));
            self.udp = target.and_then(|t| Broadcaster::new(t, "WSJTWorkstation").ok());
            self.heartbeat = Instant::now();
        }
        if let Some(udp) = self.udp.as_ref().filter(|_| self.heartbeat <= Instant::now()) {
            let _ = udp.heartbeat(); // the network may come and go
            self.heartbeat = Instant::now() + Duration::from_secs(15);
        }
    }

    /// Returns whether it was sent. There is no way to know if it arrived.
    fn send_to_logger(&mut self, q: &Qso) -> bool {
        self.check_logger();
        let result = match &self.udp {
            Some(u) => u.logged(q),
            None if self.udp_address.is_empty() => return false, // the screen says so
            None => Err(io::Error::other("check its address in Settings")),
        };
        if let Err(e) = &result {
            self.out.send(Event::Problem(format!("{} was not sent to the logging program: {e}", q.call)));
        }
        result.is_ok()
    }

    /// Use the radio until something ends it.
    fn run(&mut self) -> io::Result<End> {
        let icom = self.controls.settings.radio == RadioKind::Icom;
        if let Some(LeftKeyed::Icom(address, civ)) = self.left_keyed {
            icom::unkey(address, civ)?;
            self.left_keyed = None;
            if !self.wanted {
                return Ok(End::Unwanted);
            }
        }
        if icom && self.left_keyed.is_none() {
            return self.run_icom();
        }
        let ip = self.controls.settings.flex_ip.clone();
        let mut radio = if let Some((address, port)) = self.simulated {
            Radio::connect_to(address, port)?
        } else if ip.is_empty() {
            Radio::find()?
        } else {
            Radio::connect(ip.parse::<IpAddr>().map_err(|_| io::Error::other("the radio address in Settings is not valid"))?)?
        };
        if self.left_keyed.is_some() {
            radio.set_transmit(false)?;
            self.left_keyed = None;
        }
        // Here only to unkey the radio.
        if !self.wanted || icom {
            return Ok(End::Unwanted);
        }
        let result = self.session(&mut radio);
        self.sending = None;
        if radio.keyed() {
            // If this fails, the next connection tries again.
            self.left_keyed = radio.set_transmit(false).is_err().then_some(LeftKeyed::Flex);
        }
        self.out.send(Event::Sending(Vec::new()));
        result
    }

    fn session(&mut self, radio: &mut Radio) -> io::Result<End> {
        if radio.state.gui_clients.is_empty() {
            let id = radio.start_own_session(&self.controls.settings.flex_client_id, 14_074_000)?;
            if id != self.controls.settings.flex_client_id {
                self.controls.settings.flex_client_id = id.clone();
                self.out.send(Event::FlexClient(id));
            }
            radio.set_transmit_option("rfpower", &self.controls.settings.power.to_string())?;
        }
        let (slice, dax) = radio
            .state
            .slices
            .iter()
            .find_map(|(n, s)| Some((*n, s.get("dax").parse::<u32>().ok().filter(|d| *d > 0)?)))
            .ok_or_else(|| io::Error::other("turn on a DAX channel for a slice in your radio program"))?;
        // Transmit settings belong to the program that owns the slice.
        let owner = radio.state.slices[&slice].get("client_handle").to_string();
        if radio.state.gui_clients.contains_key(&owner) && !owner.trim_start_matches("0x").eq_ignore_ascii_case(&radio.state.handle) {
            radio.join(&owner)?;
        }
        let meters = radio.start_transmit_meters()?;
        let stream = radio.start_receive_audio(dax)?;
        let packets = receive_packets(radio.audio_socket()?, stream);
        let name = format!("Flex slice {}", radio.state.slices[&slice].get("index_letter"));
        self.out.send(Event::Connected { radio: name });

        let mut rig = FlexRig::new(radio, slice);
        let mut halver = Halver::default();
        let mut spectrum = Spectrum::default();
        let mut periods = Periods::new(self.mode(), 0);
        let mut dial = (0, String::new());
        let mut power = None;
        let mut last_audio = Instant::now();
        loop {
            rig.radio.poll(Duration::from_millis(if self.sending.is_some() { 10 } else { 30 }))?;
            if self.read_commands().is_none() {
                return Ok(End::Closing);
            }
            if !self.wanted {
                return Ok(End::Unwanted);
            }
            self.check_logger();
            // Contacts grow old, and other programs may change the database.
            if self.list_again <= Instant::now() && self.sending.is_none() {
                self.update_log();
            }
            if let Some(hz) = self.tune.take() {
                self.end_transmission(&mut rig)?;
                if let Err(e) = rig.radio.tune(slice, hz) {
                    self.out.send(Event::Problem(e.to_string()));
                }
            }
            if let Some(p) = self.power.take()
                && let Err(e) = rig.radio.set_transmit_option("rfpower", &p.to_string())
            {
                self.out.send(Event::Problem(e.to_string()));
            }
            let now_power = rig.radio.state.transmit.get("rfpower").and_then(|p| p.parse().ok());
            if now_power != power {
                power = now_power;
                power.into_iter().for_each(|p| self.out.send(Event::Power(p)));
            }
            let Some(s) = rig.radio.state.slices.get(&slice) else {
                return Err(io::Error::other("the slice was closed"));
            };
            if s.get("dax") != dax.to_string() {
                return Err(io::Error::other("the slice's DAX channel changed"));
            }
            let new = (s.freq_hz(), s.get("mode").to_string());
            if new != dial {
                if self.dial_hz != 0 && (new.0 != self.dial_hz || dial.0 != 0) {
                    // The radio was moved. Any contact belongs to the old frequency.
                    self.engine.clear();
                }
                let needs = Some("DIGU").filter(|m| new.1 != *m && !new.1.is_empty());
                self.out.send(Event::Dial { hz: new.0, radio_mode: new.1.clone(), needs });
                self.dial_hz = new.0;
                dial = new;
            }
            periods.set(self.mode(), dial.0);
            let highest = rig.highest_hz().map_or(MAX_HZ as u32, |h| h.min(MAX_HZ as u32)).saturating_sub(100);
            self.engine.set_signals(self.controls.settings.signals, self.controls.tx_hz, highest);
            self.take_decoded();
            loop {
                let (arrived, samples) = match packets.try_recv() {
                    Ok(Packet::Audio(arrived, samples)) => (arrived, samples),
                    Ok(Packet::Meters(list)) => {
                        self.read_meters(&list, &meters);
                        continue;
                    }
                    Ok(Packet::Other) => continue,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Err(io::Error::other("the radio stopped sending audio")),
                };
                last_audio = Instant::now();
                self.hear(arrived, &halver.process(&samples), &mut spectrum, &mut periods);
            }
            // Some radios send no receive audio while transmitting.
            if self.sending.is_some() {
                last_audio = Instant::now();
            }
            if last_audio.elapsed() > Duration::from_secs(3) {
                return Err(io::Error::other("the radio stopped sending audio"));
            }
            self.transmit(&mut rig)?;
            self.show_status();
        }
    }

    /// Use the Icom until something ends it.
    fn run_icom(&mut self) -> io::Result<End> {
        let s = self.controls.settings.clone();
        let (address, civ) = s.icom().map_err(io::Error::other)?;
        let radio = icom::Radio::connect(address, civ)?;
        let input = open_input(&s.icom_audio_in)?;
        // Opened now so that any problem with it shows early. Silent until used.
        let output = open_output(&s.icom_audio_out)?;
        let mut rig = IcomRig::new(radio, address, civ, output);
        let result = self.icom_session(&mut rig, input, &s.icom_audio_in, civ);
        self.sending = None;
        if rig.keyed() && rig.set_transmit(false).is_err() {
            // The guard tries too, and so does the next connection.
            self.left_keyed = Some(LeftKeyed::Icom(address, civ));
        }
        self.out.send(Event::Sending(Vec::new()));
        result
    }

    fn icom_session(&mut self, rig: &mut IcomRig, input: sound::Input, input_name: &str, civ: u8) -> io::Result<End> {
        let halvings = match input.rate {
            48_000 => 2,
            24_000 => 1,
            rate => return Err(io::Error::other(format!("set \"{}\" to 48000 Hz; it is at {rate} Hz", input_name))),
        };
        let mut halvers: Vec<Halver> = (0..halvings).map(|_| Halver::default()).collect();
        let sound = receive_sound(input);
        self.out.send(Event::Connected { radio: format!("Icom {civ:02X}") });

        let mut spectrum = Spectrum::default();
        let mut periods = Periods::new(self.mode(), 0);
        let mut dial = None;
        let (mut look, mut look_at_power) = (Instant::now(), Some(Instant::now()));
        let mut power = None;
        let mut last_audio = Instant::now();
        // When we last heard more than silence, until we complain of it.
        let mut last_sound = Some(Instant::now());
        loop {
            if self.read_commands().is_none() {
                return Ok(End::Closing);
            }
            if !self.wanted {
                return Ok(End::Unwanted);
            }
            self.check_logger();
            if self.list_again <= Instant::now() && self.sending.is_none() {
                self.update_log();
            }
            if let Some(hz) = self.tune.take() {
                self.end_transmission(rig)?;
                if let Err(e) = rig.radio.set_frequency(hz).and_then(|()| rig.radio.set_data_mode()) {
                    self.out.send(Event::Problem(e.to_string()));
                }
                look = Instant::now();
            }
            if let Some(p) = self.power.take() {
                if let Err(e) = rig.radio.set_power(p) {
                    self.out.send(Event::Problem(e.to_string()));
                }
                look_at_power = look_at_power.map(|_| Instant::now());
            }
            if look <= Instant::now() {
                let new = (rig.radio.frequency()?, rig.radio.mode()?);
                look = Instant::now() + Duration::from_millis(500);
                if dial != Some(new) {
                    dial = Some(new);
                    // Any contact belongs to the old frequency.
                    if self.dial_hz != 0 && self.dial_hz != new.0 {
                        self.engine.clear();
                    }
                    self.dial_hz = new.0;
                    let needs = (!new.1.suits_data()).then_some("USB-D");
                    self.out.send(Event::Dial { hz: new.0, radio_mode: new.1.name(), needs });
                }
            }
            if look_at_power.is_some_and(|t| t <= Instant::now()) {
                look_at_power = match rig.radio.power() {
                    Ok(p) => {
                        if power.replace(p) != Some(p) {
                            self.out.send(Event::Power(p));
                        }
                        Some(Instant::now() + Duration::from_secs(2))
                    }
                    Err(e) => {
                        // We can receive without it, so do not ask again.
                        self.out.send(Event::Problem(format!("Cannot read the transmit power: {e}")));
                        None
                    }
                };
            }
            periods.set(self.mode(), self.dial_hz);
            self.engine.set_signals(self.controls.settings.signals, self.controls.tx_hz, ICOM_FILTER_HZ - 100);
            self.take_decoded();
            loop {
                let (arrived, mut samples) = match sound.try_recv() {
                    Ok(s) => s,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Err(io::Error::other("the sound device stopped")),
                };
                if samples.is_empty() {
                    continue;
                }
                last_audio = Instant::now();
                if samples.iter().any(|s| *s != 0.0) {
                    last_sound = Some(last_audio);
                }
                for h in &mut halvers {
                    samples = h.process(&samples);
                }
                self.hear(arrived, &samples, &mut spectrum, &mut periods);
            }
            // There may be none while transmitting.
            if self.sending.is_some() {
                last_audio = Instant::now();
                last_sound = last_sound.map(|_| last_audio);
            }
            if last_sound.is_some_and(|t| t.elapsed() > Duration::from_secs(5)) {
                last_sound = None;
                self.out.send(Event::Problem(format!(
                    "Only silence from {}. Turn on RX streaming to it in SDR-Control, and let this app use the microphone in macOS Privacy settings",
                    input_name
                )));
            }
            if last_audio.elapsed() > Duration::from_secs(3) {
                return Err(io::Error::other(format!("no sound arrives from \"{}\"", input_name)));
            }
            self.transmit(rig)?;
            self.show_status();
            thread::sleep(Duration::from_millis(if self.sending.is_some() { 10 } else { 30 }));
        }
    }

    /// Tell the engine what the decoder found.
    fn take_decoded(&mut self) {
        while let Ok(d) = self.decoded.try_recv() {
            if d.mode == self.mode() {
                let period = d.start_ms / self.period_ms();
                let events = self.engine.heard(period, &d.list, now_ms());
                self.handle(events);
                if d.last_pass {
                    self.final_pass = period;
                }
            }
        }
    }

    /// Show 12 kHz audio from the radio on the waterfall, and have it decoded.
    fn hear(&mut self, arrived: u64, samples: &[f32], spectrum: &mut Spectrum, periods: &mut Periods) {
        // The waterfall waits while we transmit, when there is nothing to see.
        if self.sending.is_some() || arrived < self.hearing_from {
            spectrum.pause();
        } else {
            for row in spectrum.push(samples) {
                self.out.send(Event::Row(row));
            }
        }
        if self.sending.is_some() {
            periods.skip();
        }
        if let Some(job) = periods.push(arrived, samples) {
            // The decoder tries hardest here.
            let (his_call, listen, progress) = self.engine.focus().unwrap_or(("", self.controls.rx_hz, 0));
            let _ = self.jobs.send(DecodeJob {
                job,
                controls: Controls { rx_hz: listen, ..self.controls.clone() },
                his_call: his_call.into(),
                progress,
            });
        }
    }

    fn read_meters(&mut self, list: &[(u16, f32)], names: &std::collections::HashMap<u16, String>) {
        for (id, value) in list {
            match names.get(id).map(String::as_str) {
                Some("FWDPWR") => self.watts = 10f32.powf((value - 30.0) / 10.0),
                Some("SWR") => self.swr = *value,
                _ => continue,
            }
            if self.sending.is_some() {
                self.out.send(Event::Meters { watts: self.watts, swr: self.swr });
            }
        }
    }

    /// Unkey, if we are transmitting.
    fn end_transmission(&mut self, rig: &mut impl Rig) -> io::Result<()> {
        if self.sending.take().is_some() || rig.keyed() {
            rig.set_transmit(false)?;
            self.high_swr = None;
            self.hearing_from = now_ms() + SETTLE_MS;
            self.out.send(Event::Sending(Vec::new()));
        }
        Ok(())
    }

    /// Something is wrong: unkey, switch transmitting off, and say why.
    fn abort(&mut self, rig: &mut impl Rig, why: String) -> io::Result<()> {
        self.engine.stop();
        self.end_transmission(rig)?;
        self.out.send(Event::Problem(why.clone()));
        self.out.send(Event::TransmitOff(why));
        Ok(())
    }

    /// A tuner or amplifier prevented this transmission, which often passes.
    /// Try again at our next turn, but not for ever.
    fn blocked(&mut self, rig: &mut impl Rig, why: String) -> io::Result<()> {
        self.blocked += 1;
        if self.blocked >= MAX_BLOCKED {
            return self.abort(rig, format!("{why}, {MAX_BLOCKED} times in a row"));
        }
        self.end_transmission(rig)?;
        self.out.send(Event::Problem(format!("{why}. Trying again at the next turn")));
        Ok(())
    }

    /// Start, watch over, and end transmissions.
    fn transmit(&mut self, rig: &mut impl Rig) -> io::Result<()> {
        if self.sending.is_some() {
            return self.watch(rig);
        }
        if !self.engine.enabled() {
            // Give the radio's transmit audio back to other programs.
            return rig.release();
        }
        if !rig.prepared()
            && let Err(e) = self.prepare(rig)
        {
            return self.abort(rig, format!("Not transmitting: {e}"));
        }
        let now = now_ms();
        let period = now / self.period_ms();
        let into = now % self.period_ms();
        if !self.engine.is_our_period(period) || self.considered == period {
            return Ok(());
        }
        let not_ready = rig.not_ready();
        if into > self.period_ms() / 5 {
            self.considered = period; // too late to be decoded; wait for our next turn
            if let Some(why) = not_ready {
                self.waits += 1;
                if self.waits >= MAX_WAITS {
                    return self.abort(rig, format!("Not transmitting: {why}, for {MAX_WAITS} turns"));
                }
                self.out.send(Event::Problem(format!("Missed a turn: {why}. Trying again at the next one")));
            }
            return Ok(());
        }
        let known = self.engine.answered(period - 1) || self.final_pass >= period - 1;
        if !known && into < DECODE_WAIT_MS {
            return Ok(());
        }
        if not_ready.is_some() {
            return Ok(()); // it may be ready in a moment
        }
        self.considered = period;
        self.waits = 0;
        if self.engine.chooses() {
            match self.worked() {
                Ok(calls) => self.engine.set_worked(Some(calls)),
                Err(e) => {
                    self.engine.set_worked(None);
                    // Without this it would work the same stations again and again.
                    let mut events = self.engine.set_auto(false, now).unwrap_or_default();
                    events.extend(self.engine.set_pota(false, now).unwrap_or_default());
                    self.handle(events);
                    self.out.send(Event::Problem(format!("Auto answer and Auto work POTA are off. Cannot read the log database: {e}")));
                }
            }
        }
        let (signals, events) = self.engine.next(now);
        self.handle(events);
        if !signals.is_empty()
            && let Err(e) = self.begin(rig, signals, period * self.period_ms())
        {
            self.abort(rig, format!("Not transmitting: {e}"))?;
        }
        Ok(())
    }

    /// Get everything ready as soon as transmitting is switched on, since this
    /// takes about a second. Later calls find little or nothing to do.
    fn prepare(&mut self, rig: &mut impl Rig) -> io::Result<()> {
        if self.encoder.is_none() {
            fs::create_dir_all(&self.encoder_work)?;
            self.encoder = Some(Helper::start(&helper_path()?, &self.encoder_work)?);
        }
        rig.prepare()
    }

    fn begin(&mut self, rig: &mut impl Rig, signals: Vec<Signal>, period_start: u64) -> io::Result<()> {
        let refuse = |why: &str| Err(io::Error::other(why.to_string()));
        if let Some(why) = rig.refusal(&signals)? {
            return refuse(&why);
        }
        let mode = self.mode();
        self.prepare(rig)?;
        let mut parts = Vec::new();
        for s in &signals {
            let encoded = match self.encoder.as_mut().expect("started by prepare").encode(mode, &s.text) {
                Ok(e) => e,
                Err(e) => {
                    self.encoder = None;
                    return Err(e);
                }
            };
            let plain = |t: &str| t.replace(['<', '>'], "");
            if plain(&encoded.sent) != plain(&s.text) {
                return refuse(&format!("\"{}\" would be sent as \"{}\"", s.text, encoded.sent));
            }
            parts.push(modem::synthesize(mode, &encoded.tones, f64::from(s.freq_hz), rig.rate()));
        }
        let signal = transmit::combine(parts);

        (self.watts, self.swr, self.high_swr) = (0.0, 1.0, None);
        rig.set_transmit(true)?;
        let wait = (period_start + transmit::start_delay_ms(mode)) as i64 - now_ms() as i64;
        self.out.send(Event::Sending(signals));
        self.sending = Some(rig.send(signal, wait)?);
        Ok(())
    }

    /// Check on the transmission in progress.
    fn watch(&mut self, rig: &mut impl Rig) -> io::Result<()> {
        if !self.engine.enabled() {
            return self.end_transmission(rig); // the operator pressed stop
        }
        let Some(tx) = &mut self.sending else { return Ok(()) };
        match rig.progress(tx)? {
            Progress::Good => {}
            Progress::Unclear => return Ok(()),
            Progress::Blocked(why) => return self.blocked(rig, why),
            Progress::Failed(why) => return self.abort(rig, why),
        }
        if Instant::now() > tx.limit {
            return self.abort(rig, "Transmission ran too long".into());
        }
        if self.swr > MAX_SWR && self.watts > 1.0 {
            let since = *self.high_swr.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_millis(700) {
                return self.abort(rig, format!("Stopped: SWR is {:.1}", self.swr));
            }
        } else {
            self.high_swr = None;
        }
        if tx.done() {
            self.blocked = 0;
            self.end_transmission(rig)?;
            let events = self.engine.sent(now_ms());
            self.handle(events);
        }
        Ok(())
    }
}

fn open_input(name: &str) -> io::Result<sound::Input> {
    #[cfg(test)]
    if let Some(input) = crate::simulation::sound_input(name) {
        return Ok(input);
    }
    sound::Input::open(name)
}

fn open_output(name: &str) -> io::Result<sound::Output> {
    #[cfg(test)]
    if let Some(output) = crate::simulation::sound_output(name) {
        return Ok(output);
    }
    sound::Output::open(name)
}

/// Read sound on its own thread, so that the time it arrived is right even
/// while we wait for the radio.
fn receive_sound(mut input: sound::Input) -> Receiver<(u64, Vec<f32>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_millis(10));
            let samples = input.read();
            // Send even nothing, to notice when nobody listens any more.
            if tx.send((now_ms(), samples)).is_err() {
                return;
            }
        }
    });
    rx
}

/// Read the radio's packets on their own thread, so none are lost.
fn receive_packets(socket: AudioSocket, stream: u32) -> Receiver<Packet> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 9000];
        let mut last: Option<u8> = None;
        while let Ok(n) = socket.receive(&mut buf, Duration::from_secs(20)) {
            let packet = if let Some(mut p) = parse_audio(&buf[..n]).filter(|p| p.stream == stream) {
                // Replace lost packets with silence to keep the timing right.
                let lost = last.map_or(0, |l| p.sequence.wrapping_sub(l + 1) & 15);
                last = Some(p.sequence);
                if lost > 0 {
                    p.samples.splice(0..0, vec![0.0; usize::from(lost) * FRAMES_PER_PACKET]);
                }
                Packet::Audio(now_ms(), p.samples)
            } else if let Some(m) = parse_meters(&buf[..n]) {
                Packet::Meters(m)
            } else {
                Packet::Other
            };
            if tx.send(packet).is_err() {
                return;
            }
        }
    });
    rx
}

/// Find the decoder: next to this program, or where the build puts it.
pub fn helper_path() -> io::Result<PathBuf> {
    let name = format!("ws-decoder{}", env::consts::EXE_SUFFIX);
    let beside = env::current_exe()?.with_file_name(&name);
    let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../decoder/build").join(&name);
    [beside, built].into_iter().find(|p| p.is_file()).ok_or_else(|| io::Error::other("decoder not found; build it as the README describes"))
}

/// Where the helpers keep scratch files. The screen deletes it on closing.
pub fn work_folder(log_file: &Path) -> PathBuf {
    // The log file keeps simulated stations in one process apart.
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    log_file.hash(&mut h);
    env::temp_dir().join(format!("workstation-{}-{:x}", std::process::id(), h.finish()))
}

fn decode_jobs(jobs: &Receiver<DecodeJob>, out: &Out, decoded: &Sender<Decoded>, work: &Path) {
    let mut helper: Option<Helper> = None;
    let mut spots = PskReporter::default();
    loop {
        let Ok(DecodeJob { job, controls, his_call, progress }) = jobs.recv() else { return };
        let settings = &controls.settings;
        let result = (|| {
            if helper.is_none() {
                fs::create_dir_all(work)?;
                helper = Some(Helper::start(&helper_path()?, work)?);
            }
            let sec = job.start_ms / 1000 % 86_400;
            let utc = (sec / 3600 * 10_000 + sec / 60 % 60 * 100 + sec % 60) as u32;
            let mut request = DecodeRequest::new(job.mode, utc, job.stage);
            request.rx_hz = controls.rx_hz;
            request.tx_hz = controls.tx_hz;
            if valid_call(&settings.call) {
                request.my_call = settings.call.clone();
            }
            if valid_grid(&settings.grid) {
                request.my_grid = settings.grid[..4].to_string();
            }
            if !request.my_call.is_empty() && !his_call.is_empty() {
                request.his_call = his_call;
                request.progress = progress;
            }
            helper.as_mut().expect("started above").decode(&request, &job.audio)
        })();
        let list = match result {
            Ok(list) => list,
            Err(e) => {
                helper = None; // start a fresh one next time
                out.send(Event::Problem(format!("Decoder: {e}")));
                continue;
            }
        };
        if settings.psk_reporter && valid_call(&settings.call) && valid_grid(&settings.grid) {
            for d in &list {
                spots_from(d, &job, settings).into_iter().for_each(|s| spots.add(s));
            }
        } else {
            spots.clear();
        }
        let last_pass = job.mode.decode_stages().last() == Some(&job.stage);
        let heard = |d: &Decode| Heard {
            message: d.message.clone(),
            snr_db: d.snr_db,
            freq_hz: d.freq_hz,
            doubtful: d.low_confidence,
        };
        let _ = decoded.send(Decoded { start_ms: job.start_ms, mode: job.mode, last_pass, list: list.iter().map(heard).collect() });
        out.send(Event::Decodes { start_ms: job.start_ms, dial_hz: job.dial_hz, mode: job.mode, last_pass, list });
        // Send after decoding is done for the period, when there is time.
        if last_pass && settings.psk_reporter {
            let me = Reporter {
                call: settings.call.clone(),
                grid: settings.grid.clone(),
                program: crate::NAME.into(),
                antenna: settings.antenna.clone(),
                radio: settings.radio.name().into(),
            };
            match spots.tick(&me, (now_ms() / 1000) as u32) {
                Ok(0) => {}
                Ok(n) => out.send(Event::Spotted(n)),
                Err(e) => out.send(Event::Problem(format!("PSK Reporter: {e}"))),
            }
        }
    }
}

/// Spot confident decodes that identify the sender with a CQ or a grid.
fn spots_from(d: &Decode, job: &Job, settings: &Settings) -> Option<Spot> {
    let p = qso::parse(&d.message);
    let me = qso::base_call(&p.from) == qso::base_call(&settings.call);
    (!d.low_confidence && !p.from.is_empty() && !me && (p.cq || !p.grid.is_empty())).then(|| Spot {
        call: p.from,
        grid: p.grid,
        snr_db: d.snr_db,
        freq_hz: job.dial_hz + u64::from(d.freq_hz),
        mode: job.mode.name().into(),
        unix_s: (job.start_ms / 1000) as u32,
    })
}
