//! Background work: the radio connection, audio, decoding and spotting.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io, thread};

use flex::{FRAMES_PER_PACKET, Halver, Radio, parse_audio};
use logging::{PskReporter, Reporter, Spot};
use modem::{Decode, DecodeRequest, Helper, Mode};

use crate::message;
use crate::period::{Job, Periods};
use crate::settings::{Settings, valid_call, valid_grid};
use crate::spectrum::Spectrum;

/// What the screen asks for.
pub enum Command {
    /// New settings, or receive frequency in Hz of audio.
    Configure(Settings, u32),
    /// Move the radio to this dial frequency.
    Tune(u64),
}

/// What the screen is told.
pub enum Event {
    Connected { radio: String },
    Disconnected { why: String },
    Dial { hz: u64, radio_mode: String },
    /// One waterfall row.
    Row(Vec<f32>),
    Decodes { start_ms: u64, dial_hz: u64, mode: Mode, last_pass: bool, list: Vec<Decode> },
    /// The Flex gave us an ID to use next time.
    FlexClient(String),
    Problem(String),
    Spotted(usize),
}

/// Sends events and wakes the screen.
#[derive(Clone)]
struct Out(Sender<Event>, eframe::egui::Context);

impl Out {
    fn send(&self, e: Event) {
        let _ = self.0.send(e); // fails only while the program is closing
        self.1.request_repaint();
    }
}

struct DecodeJob {
    job: Job,
    settings: Settings,
    rx_hz: u32,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn start(ctx: eframe::egui::Context, settings: Settings) -> (Sender<Command>, Receiver<Event>) {
    let (command_tx, command_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let (job_tx, job_rx) = mpsc::channel();
    let out = Out(event_tx, ctx);
    let decode_out = out.clone();
    thread::spawn(move || decode_jobs(&job_rx, &decode_out));
    thread::spawn(move || {
        let mut link = Link { commands: command_rx, jobs: job_tx, out, settings, rx_hz: 1500, tune: None };
        // Returns Ok only when the screen has closed.
        while let Err(e) = link.run() {
            link.out.send(Event::Disconnected { why: e.to_string() });
            let retry = Instant::now() + Duration::from_secs(3);
            while Instant::now() < retry {
                if link.read_commands().is_none() {
                    return;
                }
                link.tune = None; // do not act on old clicks after reconnecting
                thread::sleep(Duration::from_millis(100));
            }
        }
    });
    (command_tx, event_rx)
}

struct Link {
    commands: Receiver<Command>,
    jobs: Sender<DecodeJob>,
    out: Out,
    settings: Settings,
    rx_hz: u32,
    tune: Option<u64>,
}

impl Link {
    /// Returns None when the screen has closed.
    fn read_commands(&mut self) -> Option<()> {
        loop {
            match self.commands.try_recv() {
                Ok(Command::Configure(s, rx)) => (self.settings, self.rx_hz) = (s, rx),
                Ok(Command::Tune(hz)) => self.tune = Some(hz),
                Err(TryRecvError::Empty) => return Some(()),
                Err(TryRecvError::Disconnected) => return None,
            }
        }
    }

    fn run(&mut self) -> io::Result<()> {
        let ip = self.settings.radio_ip.clone();
        let mut radio = if ip.is_empty() {
            Radio::find()?
        } else {
            Radio::connect(ip.parse::<IpAddr>().map_err(|_| io::Error::other("the radio address in Settings is not valid"))?)?
        };
        if radio.state.gui_clients.is_empty() {
            let id = radio.start_own_session(&self.settings.flex_client_id, 14_074_000)?;
            if id != self.settings.flex_client_id {
                self.settings.flex_client_id = id.clone();
                self.out.send(Event::FlexClient(id));
            }
        }
        let (slice, dax) = radio
            .state
            .slices
            .iter()
            .find_map(|(n, s)| Some((*n, s.get("dax").parse::<u32>().ok().filter(|d| *d > 0)?)))
            .ok_or_else(|| io::Error::other("turn on a DAX channel for a slice in your radio program"))?;
        let stream = radio.start_receive_audio(dax)?;
        let socket = radio.audio_socket()?;
        let (audio_tx, audio) = mpsc::channel::<(u64, Vec<f32>)>();
        thread::spawn(move || {
            let mut buf = [0u8; 9000];
            let mut last: Option<u8> = None;
            while let Ok(n) = socket.receive(&mut buf, Duration::from_secs(3)) {
                let Some(mut p) = parse_audio(&buf[..n]).filter(|p| p.stream == stream) else {
                    // Other packets must not hide that the audio has stopped,
                    // which the main loop notices.
                    if audio_tx.send((0, Vec::new())).is_err() {
                        return;
                    }
                    continue;
                };
                // Replace lost packets with silence to keep the timing right.
                let lost = last.map_or(0, |l| p.sequence.wrapping_sub(l + 1) & 15);
                last = Some(p.sequence);
                if lost > 0 {
                    p.samples.splice(0..0, vec![0.0; usize::from(lost) * FRAMES_PER_PACKET]);
                }
                if audio_tx.send((now_ms(), p.samples)).is_err() {
                    return;
                }
            }
        });
        let name = format!("Flex slice {}", radio.state.slices[&slice].get("index_letter"));
        self.out.send(Event::Connected { radio: name });

        let mut halver = Halver::default();
        let mut spectrum = Spectrum::default();
        let mut periods = Periods::new(self.settings.mode, 0);
        let mut dial = (0, String::new());
        let mut last_audio = Instant::now();
        loop {
            radio.poll(Duration::from_millis(30))?;
            if self.read_commands().is_none() {
                return Ok(());
            }
            if self.settings.radio_ip != ip {
                return Err(io::Error::other("radio address changed"));
            }
            if let Some(hz) = self.tune.take()
                && let Err(e) = radio.tune(slice, hz)
            {
                self.out.send(Event::Problem(e.to_string()));
            }
            let Some(s) = radio.state.slices.get(&slice) else {
                return Err(io::Error::other("the slice was closed"));
            };
            if s.get("dax") != dax.to_string() {
                return Err(io::Error::other("the slice's DAX channel changed"));
            }
            let new = (s.freq_hz(), s.get("mode").to_string());
            if new != dial {
                self.out.send(Event::Dial { hz: new.0, radio_mode: new.1.clone() });
                dial = new;
            }
            periods.set(self.settings.mode, dial.0);
            loop {
                let (arrived, samples) = match audio.try_recv() {
                    Ok(a) => a,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Err(io::Error::other("the radio stopped sending audio")),
                };
                if samples.is_empty() {
                    continue;
                }
                last_audio = Instant::now();
                let samples = halver.process(&samples);
                for row in spectrum.push(&samples) {
                    self.out.send(Event::Row(row));
                }
                if let Some(job) = periods.push(arrived, &samples) {
                    let _ = self.jobs.send(DecodeJob { job, settings: self.settings.clone(), rx_hz: self.rx_hz });
                }
            }
            if last_audio.elapsed() > Duration::from_secs(3) {
                return Err(io::Error::other("the radio stopped sending audio"));
            }
        }
    }
}

/// Find the decoder: next to this program, or where the build puts it.
fn helper_path() -> io::Result<PathBuf> {
    let name = format!("ws-decoder{}", env::consts::EXE_SUFFIX);
    let beside = env::current_exe()?.with_file_name(&name);
    let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../decoder/build").join(&name);
    [beside, built].into_iter().find(|p| p.is_file()).ok_or_else(|| io::Error::other("decoder not found; build it as the README describes"))
}

/// Where the decoder keeps scratch files. The screen deletes it on closing.
pub fn work_folder() -> PathBuf {
    env::temp_dir().join(format!("workstation-{}", std::process::id()))
}

fn decode_jobs(jobs: &Receiver<DecodeJob>, out: &Out) {
    let work = work_folder();
    let mut helper: Option<Helper> = None;
    let mut spots = PskReporter::default();
    loop {
        let Ok(DecodeJob { job, settings, rx_hz }) = jobs.recv() else { return };
        let result = (|| {
            if helper.is_none() {
                fs::create_dir_all(&work)?;
                helper = Some(Helper::start(&helper_path()?, &work)?);
            }
            let sec = job.start_ms / 1000 % 86_400;
            let utc = (sec / 3600 * 10_000 + sec / 60 % 60 * 100 + sec % 60) as u32;
            let mut request = DecodeRequest::new(job.mode, utc, job.stage);
            request.rx_hz = rx_hz;
            if valid_call(&settings.call) {
                request.my_call = settings.call.clone();
            }
            if valid_grid(&settings.grid) {
                request.my_grid = settings.grid[..4].to_string();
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
                spots_from(d, &job, &settings).into_iter().for_each(|s| spots.add(s));
            }
        } else {
            spots.clear();
        }
        let last_pass = job.mode.decode_stages().last() == Some(&job.stage);
        out.send(Event::Decodes { start_ms: job.start_ms, dial_hz: job.dial_hz, mode: job.mode, last_pass, list });
        // Send after decoding is done for the period, when there is time.
        if last_pass && settings.psk_reporter {
            let me = Reporter {
                call: settings.call.clone(),
                grid: settings.grid.clone(),
                program: concat!("Workstation ", env!("CARGO_PKG_VERSION")).into(),
                antenna: settings.antenna.clone(),
                radio: "FlexRadio".into(),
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
    let p = message::parse(&d.message);
    let me = message::base_call(&p.from) == message::base_call(&settings.call);
    (!d.low_confidence && !p.from.is_empty() && !me && (p.cq || !p.grid.is_empty())).then(|| Spot {
        call: p.from,
        grid: p.grid,
        snr_db: d.snr_db,
        freq_hz: job.dial_hz + u64::from(d.freq_hz),
        mode: job.mode.name().into(),
        unix_s: (job.start_ms / 1000) as u32,
    })
}
