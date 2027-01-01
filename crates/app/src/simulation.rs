//! Tests against a simulated Flex with other stations on the air. They run in
//! real time and need the decoder, so they only run when asked:
//!
//!   cargo test --release -p workstation -- --ignored

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use flex::{DAX_RATE, FRAMES_PER_PACKET, Halver, audio_packet, parse_audio};
use logging::{Database, Logbook, Qso, Utc};
use modem::{DecodeRequest, Helper, Mode};
use qso::{Engine, Finished, Heard};

use crate::period::Periods;
use crate::receiver::{self, Background, Command, Controls, Event, now_ms};
use crate::settings::{RadioKind, Settings};
use crate::transmit::start_delay_ms;

const RX_STREAM: u32 = 0x0400_0001;
const TX_STREAM: u32 = 0x8400_0001;
const DIAL_HZ: u64 = 14_080_000;

/// How the simulated radio should misbehave.
#[derive(Clone, Copy, Default)]
struct Faults {
    refuses_to_transmit: bool,
    high_swr: bool,
    /// A tuner blocks the radio for 20 s after the first transmission, and cuts
    /// the third one short. Then an amplifier prevents the fourth.
    tuner_blocks: bool,
    /// The other stations call CQ POTA, not plain CQ.
    they_are_in_parks: bool,
    /// The first station calls us, though we have not called CQ.
    first_calls_us: bool,
    /// Not a fault: the radio is an Icom.
    icom: bool,
}

#[derive(Default)]
struct Shared {
    keyed: AtomicBool,
    udp_port: AtomicU16,
    /// Every key-down and key-up, in Unix milliseconds.
    keying: Mutex<Vec<(bool, u64)>>,
    /// Audio that arrived while the radio was not keyed.
    stray_audio: AtomicBool,
    commands: Mutex<Vec<String>>,
    /// Messages the other station decoded from us.
    decoded: Mutex<Vec<(String, f32)>>,
    their_log: Mutex<Vec<Finished>>,
}

struct Simulation {
    shared: Arc<Shared>,
    icom: Option<Arc<icom::simulated::Simulated>>,
    background: Option<Background>,
    folder: PathBuf,
    mode: Mode,
    /// Stands in for the logging program.
    logger: UdpSocket,
    /// The most signals we have sent at once.
    most: std::cell::Cell<usize>,
    /// Whether we are sending, and waterfall rows since we last stopped.
    rows: std::cell::Cell<(bool, usize)>,
}

/// Another station on the air.
struct Station {
    call: String,
    engine: Engine,
    /// Their signal and the time it starts.
    signal: Option<(u64, Vec<f32>)>,
    tone_hz: f64,
    considered: u64,
    worked: bool,
}

/// The program's side of the radio's command connection.
fn serve(stream: TcpStream, shared: &Shared, faults: Faults) {
    let mut out = stream.try_clone().unwrap();
    let say = |out: &mut TcpStream, text: &str| drop(out.write_all(format!("{text}\n").as_bytes()));
    let mut udp_port = 0;
    say(&mut out, "V1.4.0.0");
    say(&mut out, "H12345678");
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else { break };
        let (n, command) = line.strip_prefix('C').and_then(|l| l.split_once('|')).unwrap();
        shared.commands.lock().unwrap().push(command.to_string());
        let reply = match command {
            "meter list" => "7.src=TX-#7.nam=FWDPWR#8.src=TX-#8.nam=SWR".into(),
            c if c.starts_with("stream create type=dax_rx") => format!("{RX_STREAM:08X}"),
            c if c.starts_with("stream create type=dax_tx") => format!("{TX_STREAM:08X}"),
            _ => String::new(),
        };
        say(&mut out, &format!("R{n}|0|{reply}"));
        let prevented = faults.tuner_blocks && command == "xmit 1" && shared.keying.lock().unwrap().len() == 6;
        let status = match command {
            "xmit 1" if prevented => "interlock state=READY reason=AMP:PG-XL",
            "sub client all" => "client 0x00000001 connected client_id=AAAA-1111 program=Simulated",
            "sub slice all" => "slice 0 in_use=1 RF_frequency=14.080000 mode=DIGU dax=1 tx=1 client_handle=0x00000001 index_letter=A",
            "sub tx all" | "client bind client_id=AAAA-1111" => "transmit rfpower=10 dax=0 lo=0 hi=3000",
            c if c.starts_with("stream set") => "stream 0x84000001 type=dax_tx tx=1",
            "xmit 1" if !faults.refuses_to_transmit => "interlock state=TRANSMITTING",
            _ => "",
        };
        if !status.is_empty() {
            say(&mut out, &format!("S12345678|{status}"));
        }
        if matches!(command, "sub tx all" | "xmit 0") {
            let on = command == "sub tx all" && shared.keyed.load(SeqCst) && !faults.refuses_to_transmit;
            say(&mut out, &format!("S0|interlock state={} reason=", if on { "TRANSMITTING" } else { "READY" }));
        }
        if let Some(port) = command.strip_prefix("client udpport ") {
            udp_port = port.parse().unwrap();
        }
        if command.starts_with("stream create type=dax_rx") {
            shared.udp_port.store(udp_port, SeqCst); // each connection has its own
        }
        if let Some(on) = command.strip_prefix("xmit ") {
            let on = on == "1";
            if shared.keyed.swap(on, SeqCst) != on {
                let count = {
                    let mut keying = shared.keying.lock().unwrap();
                    keying.push((on, now_ms()));
                    keying.len()
                };
                let blocked = "S0|interlock state=NOT_READY reason=AMP:TG";
                let mut out = out.try_clone().unwrap();
                match count {
                    2 if faults.tuner_blocks => {
                        say(&mut out, blocked);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(20));
                            say(&mut out, "S0|interlock state=READY reason=AMP:TG");
                        });
                    }
                    5 if faults.tuner_blocks => {
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(2));
                            say(&mut out, blocked);
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

/// The other stations, and the air between us. `their_calls` has spaces between.
fn air(udp: &UdpSocket, shared: &Shared, faults: Faults, mode: Mode, folder: PathBuf, their_calls: &str, answers_cq: bool, calls_cq: bool) {
    let period_ms = u64::from(mode.period_ms());
    let helper = |name: &str| {
        let work = folder.join(name);
        fs::create_dir_all(&work).unwrap();
        Helper::start(&receiver::helper_path().unwrap(), &work).unwrap()
    };
    let (mut decoder, mut encoder) = (helper("decoder"), helper("encoder"));
    let mut stations: Vec<Station> = their_calls
        .split(' ')
        .zip([(1200.0, true), (700.0, true), (1900.0, false)])
        .map(|(call, (tone_hz, first))| {
            let mut engine = Engine::new(period_ms);
            engine.configure(call, "EN37", period_ms);
            if faults.first_calls_us && call == "W9XYZ" {
                let us = Heard { message: "CQ K1ABC FN42".into(), snr_db: 0, freq_hz: 1200, doubtful: false };
                engine.answer(1, &us, now_ms()).unwrap();
            } else if calls_cq {
                engine.call_cq(first, if faults.they_are_in_parks { "POTA" } else { "" }, now_ms()).unwrap();
            }
            Station { call: call.into(), engine, signal: None, tone_hz, considered: 0, worked: false }
        })
        .collect();
    let mut periods = Periods::new(mode, DIAL_HZ);
    let mut halver = Halver::default();
    let mut from_us: VecDeque<Vec<f32>> = VecDeque::new();
    let mut random = 1u32;
    let (start, start_ms) = (Instant::now(), now_ms());
    udp.set_nonblocking(true).unwrap();
    let log = |events: Vec<qso::Event>, worked: &mut bool| {
        for e in events {
            if let qso::Event::Log(f) = e {
                *worked = true;
                shared.their_log.lock().unwrap().push(f);
            }
        }
    };
    for n in 0u64.. {
        let at = Duration::from_secs_f64((n * FRAMES_PER_PACKET as u64) as f64 / f64::from(DAX_RATE));
        thread::sleep(at.saturating_sub(start.elapsed()));
        let now = start_ms + at.as_millis() as u64;
        let mut buf = [0u8; 9000];
        loop {
            match udp.recv_from(&mut buf) {
                Ok((size, _)) => {
                    let p = parse_audio(&buf[..size]).unwrap();
                    assert_eq!(p.stream, TX_STREAM);
                    if shared.keyed.load(SeqCst) {
                        from_us.push_back(p.samples);
                    } else if shared.keying.lock().unwrap().last().is_none_or(|k| now_ms() - k.1 > 60) {
                        // Later than packets that were already on their way.
                        shared.stray_audio.store(true, SeqCst);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        let mut noise = || {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            (random as f32 / u32::MAX as f32 - 0.5) * 0.02
        };
        let period = now / period_ms;
        for s in &mut stations {
            if calls_cq && s.worked && s.engine.status().contacts.is_empty() {
                s.engine.stop(); // one contact is enough
            }
            if s.engine.is_our_period(period) && s.considered != period {
                s.considered = period;
                let (signals, events) = s.engine.next(now);
                log(events, &mut s.worked);
                if let [m] = &signals[..] {
                    let e = encoder.encode(mode, &m.text).unwrap();
                    s.signal = Some((period * period_ms + start_delay_ms(mode), modem::synthesize(mode, &e.tones, s.tone_hz, DAX_RATE)));
                    log(s.engine.sent(now), &mut s.worked);
                }
            }
        }
        // What the program hears: noise and their signal, or nothing while it transmits.
        let keyed = shared.keyed.load(SeqCst);
        let heard: Vec<f32> = (0..FRAMES_PER_PACKET as u64)
            .map(|i| {
                let signals = stations.iter().filter_map(|s| s.signal.as_ref());
                let their: f32 = signals
                    .map(|(t, s)| {
                        // Counted in samples: rounding to milliseconds would make
                        // false copies of the signal on other frequencies.
                        let late = (start_ms as i64 - *t as i64) * i64::from(DAX_RATE) / 1000;
                        let position = late + (n * FRAMES_PER_PACKET as u64 + i) as i64;
                        usize::try_from(position).ok().and_then(|p| s.get(p)).copied().unwrap_or(0.0)
                    })
                    .sum();
                if keyed { 0.0 } else { noise() + 0.02 * their }
            })
            .collect();
        let port = shared.udp_port.load(SeqCst);
        if port != 0 {
            let to = SocketAddr::from(([127, 0, 0, 1], port));
            let _ = udp.send_to(&audio_packet(RX_STREAM, (n % 16) as u8, &heard), to);
            if keyed && n % 20 == 0 {
                // 10 W, and SWR 1.2 or 5.
                let swr: i16 = if faults.high_swr { 5 * 128 } else { 154 };
                let mut p = audio_packet(0, 0, &[0.0]);
                p[14..16].copy_from_slice(&0x8002u16.to_be_bytes());
                p[28..36].copy_from_slice(&[0, 7, 20, 0, 0, 8, swr.to_be_bytes()[0], swr.to_be_bytes()[1]]);
                let _ = udp.send_to(&p, to);
            }
        }
        // What they hear.
        let sent = from_us.pop_front().unwrap_or_else(|| vec![0.0; FRAMES_PER_PACKET]);
        let ours: Vec<f32> = sent.iter().map(|v| 0.02 * v + noise()).collect();
        if let Some(job) = periods.push(now, &halver.process(&ours)) {
            let found = decoder.decode(&DecodeRequest::new(mode, 0, job.stage), &job.audio).unwrap();
            let period = job.start_ms / period_ms;
            for d in &found {
                shared.decoded.lock().unwrap().push((d.message.clone(), d.dt_s));
            }
            let heard: Vec<Heard> = found
                .iter()
                .map(|d| Heard { message: d.message.clone(), snr_db: d.snr_db, freq_hz: d.freq_hz, doubtful: d.low_confidence })
                .collect();
            for s in &mut stations {
                // An operator who answers our CQ, and also when we call later.
                let call = heard.iter().find(|h| h.message.starts_with("CQ ") || h.message.starts_with(&s.call));
                if let Some(h) = call.filter(|_| answers_cq && !s.worked && !s.engine.enabled()) {
                    s.engine.answer(period, h, now).unwrap();
                } else {
                    log(s.engine.heard(period, &heard, now), &mut s.worked);
                }
            }
        }
    }
}

/// Passes sound between the simulated air, which expects a Flex, and the sound
/// devices of an Icom.
fn icom_sound(air: SocketAddr, shared: &Arc<Shared>, name: &str) {
    let (received, played) = (ring(&format!("Simulated {name} Out")), ring(&format!("Simulated {name} In")));
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    shared.udp_port.store(socket.local_addr().unwrap().port(), SeqCst);
    let (from_air, shared) = (socket.try_clone().unwrap(), shared.clone());
    thread::spawn(move || {
        let (mut buf, mut last) = ([0u8; 9000], 0.0);
        while let Ok(n) = from_air.recv(&mut buf) {
            let Some(p) = parse_audio(&buf[..n]).filter(|p| p.stream == RX_STREAM) else { continue };
            received.write(p.samples.iter().flat_map(|v| [(std::mem::replace(&mut last, *v) + v) / 2.0, *v]));
        }
    });
    thread::spawn(move || {
        let (start, mut halver) = (Instant::now(), Halver::default());
        for n in 0u64.. {
            thread::sleep(Duration::from_secs_f64((n * 256) as f64 / 48_000.0).saturating_sub(start.elapsed()));
            let sound: Vec<f32> = (0..256).map(|_| played.take().unwrap_or(0.0)).collect();
            let sound = halver.process(&sound);
            // All of it while transmitting, and otherwise only what should not be.
            if shared.keyed.load(SeqCst) || sound.iter().any(|v| *v != 0.0) {
                let _ = socket.send_to(&audio_packet(TX_STREAM, (n % 16) as u8, &sound), air);
            }
        }
    });
}

impl Simulation {
    fn start(name: &str, mode: Mode, their_calls: &'static str, answers_cq: bool, calls_cq: bool, faults: Faults) -> Simulation {
        let folder = env::temp_dir().join(format!("workstation-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let shared = Arc::new(Shared::default());
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let radio = (tcp.local_addr().unwrap(), udp.local_addr().unwrap().port());
        let s = shared.clone();
        thread::spawn(move || {
            for c in tcp.incoming() {
                let s = s.clone();
                thread::spawn(move || serve(c.unwrap(), &s, faults));
            }
        });
        let radio_sound = udp.local_addr().unwrap();
        let (s, f) = (shared.clone(), folder.clone());
        thread::spawn(move || air(&udp, &s, faults, mode, f, their_calls, answers_cq, calls_cq));

        let logger = UdpSocket::bind("127.0.0.1:0").unwrap();
        logger.set_nonblocking(true).unwrap();
        let log_address = logger.local_addr().unwrap().to_string();
        let mut settings = Settings { call: "K1ABC".into(), grid: "FN42ab".into(), mode, log_address, park: "US-1234".into(), pota_session: "48213".into(), ..Default::default() };
        let icom = faults.icom.then(|| {
            let icom = icom::simulated::Simulated::start(0xB6);
            icom.turn_dial(DIAL_HZ);
            icom.choose_data_mode();
            let s = shared.clone();
            icom.state().on_key = Some(Box::new(move |on| {
                s.keyed.store(on, SeqCst);
                s.keying.lock().unwrap().push((on, now_ms()));
            }));
            icom_sound(radio_sound, &shared, name);
            settings.radio = RadioKind::Icom;
            (settings.icom_ip, settings.icom_port) = (icom.address.ip().to_string(), icom.address.port().to_string());
            settings.icom_civ = "B6".into();
            (settings.icom_audio_in, settings.icom_audio_out) = (format!("Simulated {name} Out"), format!("Simulated {name} In"));
            Arc::new(icom)
        });
        let controls = Controls { settings, rx_hz: 1200, tx_hz: 1700 };
        let background = receiver::start(Default::default(), controls.clone(), folder.join("log.adi"), Some(radio));
        background.send(Command::Configure(controls));
        thread::sleep(Duration::from_millis(500));
        assert!(shared.commands.lock().unwrap().is_empty(), "connected without being asked");
        background.send(Command::Connect);
        let s = Simulation { shared, icom, background: Some(background), folder, mode, logger, most: Default::default(), rows: Default::default() };
        s.wait_connected();
        s
    }

    fn send(&self, c: Command) {
        self.background.as_ref().unwrap().send(c);
    }

    fn wait_connected(&self) {
        self.wait(10, "connection", |e| matches!(e, Event::Connected { .. }).then_some(()));
    }

    /// Contacts the logging program was sent since the last time we asked, in
    /// WSJT-X's "QSO Logged" and "Logged ADIF" messages.
    fn sent_to_logger(&self) -> (Vec<String>, Vec<String>) {
        thread::sleep(Duration::from_millis(300));
        let (mut logged, mut adif) = (Vec::new(), Vec::new());
        let mut buf = [0u8; 2000];
        while let Ok(n) = self.logger.recv(&mut buf) {
            let text = String::from_utf8_lossy(&buf[..n]).to_string();
            match buf[11] {
                5 => logged.push(text),
                12 => adif.push(text),
                _ => {}
            }
        }
        (logged, adif)
    }

    /// Wait for an event that `pick` accepts.
    fn wait<T>(&self, seconds: u64, what: &str, mut pick: impl FnMut(Event) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(seconds);
        let events = &self.background.as_ref().unwrap().events;
        while let Ok(e) = events.recv_timeout(end.saturating_duration_since(Instant::now())) {
            let s = now_ms() as f64 / 1000.0 % 60.0;
            match &e {
                Event::Sending(list) => self.rows.set((!list.is_empty(), 0)),
                Event::Row(_) => {
                    let (sending, rows) = self.rows.get();
                    assert!(!sending, "the waterfall moved while sending");
                    self.rows.set((false, rows + 1));
                }
                _ => {}
            }
            match &e {
                Event::Problem(p) | Event::Lost { why: p } => println!("{s:6.2} [{what}] {p}"),
                Event::Sending(list) if !list.is_empty() => {
                    self.most.set(self.most.get().max(list.len()));
                    let list: Vec<_> = list.iter().map(|s| format!("{} at {}", s.text, s.freq_hz)).collect();
                    println!("{s:6.2} [{what}] sending {}", list.join(" | "));
                }
                Event::Decodes { list, .. } if !list.is_empty() => {
                    println!("{s:6.2} [{what}] heard {:?}", list.iter().map(|d| &d.message).collect::<Vec<_>>());
                }
                _ => {}
            }
            if let Some(t) = pick(e) {
                return t;
            }
        }
        panic!("timed out waiting for {what}");
    }

    fn wait_problem(&self, seconds: u64, text: &str) {
        self.wait(seconds, text, |e| matches!(e, Event::Problem(p) if p.contains(text)).then_some(()));
    }

    fn wait_sending(&self, seconds: u64) {
        self.wait(seconds, "transmission", |e| matches!(e, Event::Sending(l) if !l.is_empty()).then_some(()));
    }

    fn keyed(&self) -> bool {
        self.shared.keyed.load(SeqCst)
    }

    /// Checks that hold for every transmission.
    fn check_keying(&self) {
        assert!(!self.keyed(), "left transmitting");
        assert!(!self.shared.stray_audio.load(SeqCst), "sent audio while not keyed");
        let period = u64::from(self.mode.period_ms());
        for pair in self.shared.keying.lock().unwrap().chunks(2) {
            let [(true, on), (false, off)] = pair else { panic!("unpaired keying") };
            assert_eq!(on / period, off / period, "transmission ran into the next period");
        }
    }
}

impl Drop for Simulation {
    fn drop(&mut self) {
        self.background = None;
        let _ = fs::remove_dir_all(receiver::work_folder(&self.folder.join("log.adi")));
        let _ = fs::remove_dir_all(&self.folder);
    }
}

/// What should happen after the last contact.
enum Then {
    /// Send this CQ message again.
    Cq(&'static str),
    Stop,
    /// Listen, with auto answer or Auto work POTA on.
    Listen,
}

/// `calls` gives each station and the audio frequency we should work it on.
fn check_contacts(s: &Simulation, calls: &[(&str, u64)], then: Then) {
    let mut last = None;
    for _ in calls {
        last = Some(s.wait(140, "logged contact", |e| match e {
            Event::Logged(q) => Some(*q),
            _ => None,
        }));
    }
    match &then {
        Then::Cq(cq) => {
            s.wait(60, "CQ again", |e| matches!(e, Event::Sending(l) if l.iter().any(|s| s.text == *cq)).then_some(()));
            s.wait(20, "end of CQ", |e| matches!(e, Event::Sending(l) if l.is_empty()).then_some(()));
            s.send(Command::Stop);
        }
        Then::Stop => s.wait_problem(40, "Contact complete"),
        Then::Listen => s.wait(40, "nobody left", |e| matches!(e, Event::Qso(q) if q.contacts.is_empty() && q.enabled && (q.auto || q.pota)).then_some(())),
    }
    let count = s.shared.keying.lock().unwrap().len();
    thread::sleep(Duration::from_millis(2 * u64::from(s.mode.period_ms()) + 500));
    assert_eq!(s.shared.keying.lock().unwrap().len(), count, "went on transmitting");
    s.check_keying();
    let decoded = s.shared.decoded.lock().unwrap();
    println!("they decoded: {decoded:?}");
    // The decoder now and then finds a message in the noise, which is not ours.
    let ours: Vec<_> = decoded.iter().filter(|(m, _)| m.contains("K1ABC")).collect();
    assert!(ours.len() >= calls.len() && ours.iter().all(|(_, dt)| dt.abs() < 0.15), "badly timed");
    let file = Logbook::new(s.folder.join("log.adi"));
    let ours: Vec<_> = file.contacts().unwrap().into_iter().map(|c| c.0).collect();
    let (database, copied) = Database::open(&s.folder.join("log.sqlite"), &file).unwrap();
    assert!(copied.is_none(), "the program made it");
    let long_ago = Utc::from_unix_ms(0);
    let in_order = |mut list: Vec<Qso>| {
        list.sort_by_key(|q| (q.start, q.call.clone()));
        list
    };
    assert_eq!(in_order(database.since(long_ago).unwrap()), in_order(ours.clone()), "the same in both logs");
    assert_eq!(database.worked_since("20m", long_ago).unwrap().len(), calls.len());
    let session: Vec<Qso> = database.pota_session(48213).unwrap().into_iter().map(|c| c.0).collect();
    assert_eq!(in_order(session), in_order(ours.clone()), "logged with the POTA session");
    let theirs = s.shared.their_log.lock().unwrap();
    assert_eq!((ours.len(), theirs.len()), (calls.len(), calls.len()));
    let (logged, adif) = s.sent_to_logger();
    assert_eq!((logged.len(), adif.len()), (calls.len(), calls.len()), "messages to the logging program");
    for (call, hz) in calls {
        let q = ours.iter().find(|q| q.call == *call).expect("in the log");
        assert_eq!(q.grid, "EN37");
        assert!(q.freq_hz.abs_diff(DIAL_HZ + hz) <= 3, "{call} at {}", q.freq_hz);
        let report = format!("{:+03}", q.report_sent.parse::<i32>().unwrap());
        assert!(theirs.iter().any(|t| format!("{:+03}", t.report_received.unwrap()) == report), "{report} not in their log");
        assert!(logged.iter().any(|m| m.contains(call)) && adif.iter().any(|m| m.contains(&format!("<call:{}>{call}", call.len()))), "{adif:?}");
        assert!(q.my_park == "US-1234" && adif.iter().all(|m| m.contains("<my_sig:4>POTA <my_sig_info:7>US-1234")), "{adif:?}");
    }
    s.send(Command::Resend(Box::new(last.unwrap())));
    s.wait_problem(2, "Sent ");
    let (logged, adif) = s.sent_to_logger();
    assert_eq!((logged.len(), adif.len()), (1, 1), "sent again");
    if matches!(then, Then::Listen) {
        s.send(Command::AutoAnswer(false));
        s.send(Command::AutoPota(false));
        s.wait_problem(2, " is off");
        thread::sleep(Duration::from_millis(500));
    }
    let commands = s.shared.commands.lock().unwrap();
    assert!(s.icom.is_some() || commands.iter().any(|c| c == "transmit set dax=1") && commands.iter().any(|c| c.starts_with("stream remove")));
}

#[test]
#[ignore = "takes about two minutes"]
fn cq_is_answered() {
    let s = Simulation::start("cq", Mode::Ft8, "W9XYZ", true, false, Faults::default());
    s.send(Command::CallCq { first: true, tag: "POTA" });
    check_contacts(&s, &[("W9XYZ", 1200)], Then::Cq("CQ POTA K1ABC FN42"));
}

#[test]
#[ignore = "takes about two minutes"]
fn three_stations_answer_cq() {
    let s = Simulation::start("three", Mode::Ft8, "W9XYZ N0AA G4ABC", true, false, Faults::default());
    s.send(Command::CallCq { first: true, tag: "" });
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700), ("G4ABC", 1900)], Then::Cq("CQ K1ABC FN42"));
    assert_eq!(s.most.get(), 3, "signals at once");
}

/// Nobody answers our CQ, but two stations call CQ POTA.
#[test]
#[ignore = "takes about two minutes"]
fn cq_mode_works_pota_stations() {
    let faults = Faults { they_are_in_parks: true, ..Default::default() };
    let s = Simulation::start("parks", Mode::Ft8, "W9XYZ N0AA", false, true, faults);
    s.send(Command::AutoPota(true));
    s.send(Command::CallCq { first: false, tag: "" });
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700)], Then::Cq("CQ K1ABC FN42"));
}

/// Auto work POTA with nothing else on, in both the even and odd periods.
#[test]
#[ignore = "takes about two minutes"]
fn pota_stations_are_worked() {
    let faults = Faults { they_are_in_parks: true, ..Default::default() };
    let s = Simulation::start("pota", Mode::Ft4, "W9XYZ N0AA G4ABC", false, true, faults);
    s.send(Command::AutoPota(true));
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700), ("G4ABC", 1900)], Then::Listen);
}

/// With only Auto work POTA on, one station calls us while another is in a park.
#[test]
#[ignore = "takes about a minute"]
fn auto_work_pota_works_a_caller() {
    let faults = Faults { they_are_in_parks: true, first_calls_us: true, ..Default::default() };
    let s = Simulation::start("pota-caller", Mode::Ft4, "W9XYZ N0AA", false, true, faults);
    s.send(Command::AutoPota(true));
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700)], Then::Listen);
}

/// The program chooses them itself, from both the even and odd periods.
#[test]
#[ignore = "takes about two minutes"]
fn auto_answers() {
    let s = Simulation::start("auto", Mode::Ft4, "W9XYZ N0AA G4ABC", false, true, Faults::default());
    s.send(Command::AutoAnswer(true));
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700), ("G4ABC", 1900)], Then::Listen);
    assert_eq!(s.most.get(), 2, "signals at once");
}

/// One station calls us while another calls CQ.
#[test]
#[ignore = "takes about a minute"]
fn auto_answer_works_a_caller() {
    let faults = Faults { first_calls_us: true, ..Default::default() };
    let s = Simulation::start("caller", Mode::Ft4, "W9XYZ N0AA", false, true, faults);
    s.send(Command::AutoAnswer(true));
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700)], Then::Listen);
}

/// Two can be worked together. G4ABC transmits in the other periods.
#[test]
#[ignore = "takes about two minutes"]
fn works_selected_stations() {
    let s = Simulation::start("selected", Mode::Ft4, "W9XYZ N0AA G4ABC", false, true, Faults::default());
    let mut found: Vec<(u64, Heard)> = Vec::new();
    s.wait(40, "three CQs", |e| {
        let Event::Decodes { start_ms, list, .. } = e else { return None };
        for d in list.iter().filter(|d| d.message.starts_with("CQ ")) {
            found.retain(|f| f.1.message != d.message);
            found.push((start_ms, Heard { message: d.message.clone(), snr_db: d.snr_db, freq_hz: d.freq_hz, doubtful: false }));
        }
        (found.len() == 3).then_some(())
    });
    // One double-click after another.
    for f in found {
        s.send(Command::Work(vec![f]));
        thread::sleep(Duration::from_millis(700));
    }
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700), ("G4ABC", 1900)], Then::Stop);
    assert_eq!(s.most.get(), 2, "signals at once");
}

#[test]
#[ignore = "takes about a minute"]
fn answers_a_cq() {
    let s = Simulation::start("answer", Mode::Ft4, "W9XYZ", false, true, Faults::default());
    let (start_ms, heard) = s.wait(30, "CQ", |e| match e {
        Event::Decodes { start_ms, list, .. } => list.iter().find(|d| d.message.starts_with("CQ W9XYZ")).map(|d| {
            (start_ms, Heard { message: d.message.clone(), snr_db: d.snr_db, freq_hz: d.freq_hz, doubtful: false })
        }),
        _ => None,
    });
    s.send(Command::Answer { start_ms, heard });
    check_contacts(&s, &[("W9XYZ", 1700)], Then::Stop);
}

#[test]
#[ignore = "takes about a minute"]
fn stops_at_once_and_when_closing() {
    let mut s = Simulation::start("stop", Mode::Ft8, "W9XYZ", false, false, Faults::default());
    s.send(Command::CallCq { first: now_ms() / 15_000 % 2 == 1, tag: "" });
    s.wait_sending(35);
    thread::sleep(Duration::from_secs(2));
    assert!(s.keyed());
    let asked = Instant::now();
    s.send(Command::Stop);
    while s.keyed() {
        assert!(asked.elapsed() < Duration::from_millis(200), "slow to stop");
        thread::sleep(Duration::from_millis(1));
    }
    println!("stopped in {:?}", asked.elapsed());
    s.wait(1, "end", |e| matches!(e, Event::Sending(l) if l.is_empty()).then_some(()));
    // Close the program while it is transmitting.
    s.send(Command::CallCq { first: now_ms() / 15_000 % 2 == 1, tag: "" });
    s.wait_sending(35);
    thread::sleep(Duration::from_secs(1));
    assert!(s.keyed());
    s.background = None;
    thread::sleep(Duration::from_millis(100));
    s.check_keying();
}

/// Disconnecting stops a transmission, and lasts until we are asked to connect.
#[test]
#[ignore = "takes about a minute"]
fn disconnects_and_connects_again() {
    let s = Simulation::start("connect", Mode::Ft4, "W9XYZ", false, false, Faults::default());
    let disconnected = |s: &Simulation| s.wait(2, "disconnection", |e| matches!(e, Event::Disconnected).then_some(()));
    let stays_away = |s: &Simulation| {
        thread::sleep(Duration::from_millis(200));
        let count = s.shared.commands.lock().unwrap().len();
        s.send(Command::CallCq { first: true, tag: "" });
        s.send(Command::Tune(7_074_000));
        thread::sleep(Duration::from_secs(5));
        assert_eq!(s.shared.commands.lock().unwrap().len(), count, "used the radio");
    };
    s.send(Command::CallCq { first: true, tag: "" });
    s.wait_sending(35);
    thread::sleep(Duration::from_secs(1));
    assert!(s.keyed());
    let asked = Instant::now();
    s.send(Command::Disconnect);
    while s.keyed() {
        assert!(asked.elapsed() < Duration::from_millis(200), "slow to stop");
        thread::sleep(Duration::from_millis(1));
    }
    disconnected(&s);
    stays_away(&s);

    // Nothing asked for while disconnected happens now.
    s.send(Command::Connect);
    s.wait_connected();
    thread::sleep(Duration::from_secs(16));
    assert!(!s.keyed() && !s.shared.commands.lock().unwrap().iter().any(|c| c.contains("7.074")));

    // Choosing another radio disconnects, and an Icom needs more settings.
    let mut settings = Settings { call: "K1ABC".into(), grid: "FN42ab".into(), mode: Mode::Ft4, radio: RadioKind::Icom, ..Default::default() };
    let configure = |settings: &Settings| s.send(Command::Configure(Controls { settings: settings.clone(), rx_hz: 1200, tx_hz: 1700 }));
    configure(&settings);
    disconnected(&s);
    s.send(Command::Connect);
    s.wait_problem(2, "Enter the Icom's IP address in Settings");
    stays_away(&s);
    settings.radio = RadioKind::Flex;
    configure(&settings);
    s.send(Command::Connect);
    s.wait_connected();
    s.check_keying();
}

/// The simulated sound device of this name.
fn ring(name: &str) -> Arc<sound::Ring> {
    static RINGS: LazyLock<Mutex<HashMap<String, Arc<sound::Ring>>>> = LazyLock::new(Default::default);
    RINGS.lock().unwrap().entry(name.into()).or_default().clone()
}

pub fn sound_input(name: &str) -> Option<sound::Input> {
    name.starts_with("Simulated").then(|| sound::Input::simulated(ring(name), 48_000))
}

pub fn sound_output(name: &str) -> Option<sound::Output> {
    name.starts_with("Simulated").then(|| sound::Output::simulated(ring(name), 48_000))
}

#[test]
#[ignore = "takes about two minutes"]
fn icom_works_three_stations() {
    let s = Simulation::start("icom-three", Mode::Ft8, "W9XYZ N0AA G4ABC", true, false, Faults { icom: true, ..Default::default() });
    s.send(Command::CallCq { first: true, tag: "" });
    check_contacts(&s, &[("W9XYZ", 1200), ("N0AA", 700), ("G4ABC", 1900)], Then::Cq("CQ K1ABC FN42"));
    assert_eq!(s.most.get(), 3, "signals at once");
}

#[test]
#[ignore = "takes about a minute"]
fn icom_answers_a_cq() {
    let s = Simulation::start("icom-answer", Mode::Ft4, "W9XYZ", false, true, Faults { icom: true, ..Default::default() });
    s.send(Command::AutoAnswer(true));
    check_contacts(&s, &[("W9XYZ", 1200)], Then::Listen);
}

/// Every way an Icom transmission can end early.
#[test]
#[ignore = "takes about two minutes"]
fn icom_stops() {
    let mut s = Simulation::start("icom-stop", Mode::Ft4, "W9XYZ", false, false, Faults { icom: true, ..Default::default() });
    let icom = s.icom.clone().unwrap();
    let send_cq = |s: &Simulation| {
        s.send(Command::CallCq { first: true, tag: "" });
        s.wait_sending(20);
        thread::sleep(Duration::from_secs(2));
        assert!(s.keyed());
    };
    let unkeyed_within = |s: &Simulation, ms: u64| {
        let asked = Instant::now();
        while s.keyed() {
            assert!(asked.elapsed() < Duration::from_millis(ms), "slow to stop");
            thread::sleep(Duration::from_millis(1));
        }
        println!("stopped in {:?}", asked.elapsed());
    };
    let off = |s: &Simulation, text: &str| s.wait(5, text, |e| matches!(e, Event::TransmitOff(why) if why.contains(text)).then_some(()));
    // The operator stops it, here or at the radio, or changes band.
    send_cq(&s);
    s.send(Command::Stop);
    unkeyed_within(&s, 200);
    send_cq(&s);
    s.send(Command::Tune(7_047_500));
    unkeyed_within(&s, 200);
    assert_eq!(icom.frequency(), 7_047_500);
    send_cq(&s);
    icom.state().key(false);
    off(&s, "stopped transmitting");
    // Power is set while receiving, and the radio's own is shown.
    s.send(Command::Power(35));
    s.wait(3, "power", |e| matches!(e, Event::Power(35)).then_some(()));
    // The radio refuses, or is in the wrong mode.
    icom.state().refuses_to_transmit = true;
    s.send(Command::CallCq { first: true, tag: "" });
    s.wait(20, "refusal", |e| matches!(e, Event::TransmitOff(why) if why.contains("must let programs transmit")).then_some(()));
    icom.state().refuses_to_transmit = false;
    // Control is lost: stop as soon as it is back.
    send_cq(&s);
    icom.state().dead = true;
    off(&s, "lost the radio");
    assert!(s.keyed());
    icom.state().dead = false;
    unkeyed_within(&s, 4000);
    s.wait_connected();
    // Disconnecting, and closing the program.
    send_cq(&s);
    s.send(Command::Disconnect);
    unkeyed_within(&s, 200);
    s.wait(2, "disconnection", |e| matches!(e, Event::Disconnected).then_some(()));
    s.send(Command::Connect);
    s.wait_connected();
    send_cq(&s);
    s.background = None;
    thread::sleep(Duration::from_millis(100));
    assert!(!s.keyed() && !s.shared.stray_audio.load(SeqCst));
}

/// Receives with a simulated Icom.
#[test]
#[ignore = "takes about a minute"]
fn receives_with_an_icom() {
    let radio = icom::simulated::Simulated::start(0x94);
    let folder = env::temp_dir().join(format!("workstation-test-{}-icom", process::id()));
    fs::create_dir_all(&folder).unwrap();
    // Every FT4 period a station calls CQ, at 48 kHz. Silent until told.
    let silent = Arc::new(AtomicBool::new(true));
    let (quiet, work) = (silent.clone(), folder.join("encoder"));
    fs::create_dir_all(&work).unwrap();
    let e = Helper::start(&receiver::helper_path().unwrap(), &work).unwrap().encode(Mode::Ft4, "CQ W9XYZ EN37").unwrap();
    let received = ring("Simulated Out");
    thread::spawn(move || {
        let signal = modem::synthesize(Mode::Ft4, &e.tones, 1200.0, 48_000);
        let (start, start_ms) = (Instant::now(), now_ms());
        let mut random = 1u32;
        for n in 0u64.. {
            thread::sleep(Duration::from_millis(n * 10).saturating_sub(start.elapsed()));
            let first = (start_ms % 7500 + n * 10) % 7500 * 48;
            let silent = quiet.load(SeqCst);
            received.write((first..first + 480).map(|i| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                let noise = (random as f32 / u32::MAX as f32 - 0.5) * 0.02;
                let their = (i as usize).checked_sub(start_delay_ms(Mode::Ft4) as usize * 48).and_then(|i| signal.get(i));
                if silent { 0.0 } else { noise + 0.02 * their.copied().unwrap_or(0.0) }
            }));
        }
    });

    let mut settings = Settings {
        call: "K1ABC".into(),
        grid: "FN42ab".into(),
        mode: Mode::Ft4,
        radio: RadioKind::Icom,
        icom_ip: radio.address.ip().to_string(),
        icom_port: radio.address.port().to_string(),
        icom_civ: "B6".into(),
        icom_audio_in: "No Such Device".into(),
        icom_audio_out: "Simulated In".into(),
        ..Default::default()
    };
    let controls = |settings: &Settings| Controls { settings: settings.clone(), rx_hz: 1200, tx_hz: 1700 };
    let background = receiver::start(Default::default(), controls(&settings), folder.join("log.adi"), None);
    let wait = |seconds: u64, what: &str, pick: &mut dyn FnMut(&Event) -> bool| {
        let end = Instant::now() + Duration::from_secs(seconds);
        while let Ok(e) = background.events.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if let Event::Problem(p) | Event::Lost { why: p } = &e {
                println!("[{what}] {p}");
            }
            if pick(&e) {
                return;
            }
        }
        panic!("timed out waiting for {what}");
    };
    let connect = |settings: &Settings| {
        background.send(Command::Configure(controls(settings)));
        background.send(Command::Connect);
    };
    // Mistakes in the settings are explained.
    connect(&settings);
    wait(10, "CI-V address", &mut |e| matches!(e, Event::Lost { why } if why.contains("uses 94")));
    settings.icom_civ = "94".into();
    connect(&settings);
    wait(10, "device", &mut |e| matches!(e, Event::Lost { why } if why.contains("No Such Device")));
    settings.icom_audio_in = "Simulated Out".into();
    connect(&settings);
    wait(10, "connection", &mut |e| matches!(e, Event::Connected { radio } if radio == "Icom 94"));
    wait(3, "dial", &mut |e| matches!(e, Event::Dial { hz: 14_200_000, radio_mode, needs: Some("USB-D") } if radio_mode == "LSB"));
    wait(3, "power", &mut |e| matches!(e, Event::Power(50)));
    wait(10, "silence", &mut |e| matches!(e, Event::Problem(p) if p.contains("Only silence")));

    silent.store(false, SeqCst);
    background.send(Command::Tune(14_080_000));
    background.send(Command::Power(20));
    let (mut dial, mut power) = (false, false);
    wait(3, "changes", &mut |e| {
        dial |= matches!(e, Event::Dial { hz: 14_080_000, radio_mode, needs: None } if radio_mode == "USB-D");
        power |= matches!(e, Event::Power(20));
        dial && power
    });
    assert_eq!(radio.frequency(), 14_080_000);
    let (mut decodes, mut peak) = (0, 0);
    wait(35, "decodes", &mut |e| {
        match e {
            Event::Row(row) => {
                let top = (0..row.len()).max_by(|a, b| row[*a].total_cmp(&row[*b])).unwrap();
                peak += usize::from((1190..1290).contains(&(top * 4000 / (row.len() - 1))));
            }
            Event::Decodes { dial_hz, list, .. } => {
                println!("{:?}", list.iter().map(|d| (&d.message, d.snr_db, d.dt_s, d.freq_hz)).collect::<Vec<_>>());
                assert!(list.iter().any(|d| d.message == "CQ W9XYZ EN37" && d.dt_s.abs() < 0.3 && d.freq_hz.abs_diff(1200) < 5));
                assert_eq!(*dial_hz, 14_080_000);
                decodes += 1;
            }
            _ => {}
        }
        decodes == 3
    });
    assert!(peak > 50, "the signal shows in only {peak} waterfall rows");

    // The dial is followed.
    radio.turn_dial(7_047_500);
    wait(3, "dial", &mut |e| matches!(e, Event::Dial { hz: 7_047_500, .. }));
    background.send(Command::Disconnect);
    wait(3, "disconnection", &mut |e| matches!(e, Event::Disconnected));
    assert!(!radio.state().has_transmitted && ring("Simulated In").is_empty());
    drop(background);
    let _ = fs::remove_dir_all(receiver::work_folder(&folder.join("log.adi")));
    let _ = fs::remove_dir_all(&folder);
}

#[test]
#[ignore = "takes about a minute"]
fn stops_on_high_swr() {
    let s = Simulation::start("swr", Mode::Ft4, "W9XYZ", false, false, Faults { high_swr: true, ..Default::default() });
    s.send(Command::CallCq { first: true, tag: "" });
    s.wait_problem(20, "SWR is 5.0");
    s.wait(2, "the reason", |e| matches!(e, Event::TransmitOff(why) if why.contains("SWR")).then_some(()));
    thread::sleep(Duration::from_secs(16)); // must not try again
    s.check_keying();
    assert_eq!(s.shared.keying.lock().unwrap().len(), 2);
}

#[test]
#[ignore = "takes about a minute"]
fn stops_when_the_radio_will_not_transmit() {
    let s = Simulation::start("refuse", Mode::Ft4, "W9XYZ", false, false, Faults { refuses_to_transmit: true, ..Default::default() });
    s.send(Command::CallCq { first: true, tag: "" });
    s.wait_problem(20, "did not transmit");
    s.check_keying();
    // Nor above the radio's transmit filter, or after changing band.
    let settings = Settings { call: "K1ABC".into(), grid: "FN42ab".into(), mode: Mode::Ft4, ..Default::default() };
    s.send(Command::Configure(Controls { settings, rx_hz: 1200, tx_hz: 2950 }));
    s.send(Command::CallCq { first: true, tag: "" });
    s.wait_problem(20, "filter ends at 3000");
    s.send(Command::CallCq { first: true, tag: "" });
    s.send(Command::Tune(7_047_500));
    thread::sleep(Duration::from_secs(16));
    assert_eq!(s.shared.keying.lock().unwrap().len(), 2);
}

/// CQ goes on after the tuner held the radio back for a while.
#[test]
#[ignore = "takes about a minute"]
fn goes_on_after_the_tuner_blocks() {
    let s = Simulation::start("tuner", Mode::Ft4, "W9XYZ", false, false, Faults { tuner_blocks: true, ..Default::default() });
    let cq = |e| matches!(e, Event::Sending(l) if l.first().is_some_and(|m| m.text == "CQ K1ABC FN42")).then_some(());
    s.send(Command::CallCq { first: true, tag: "" });
    s.wait(20, "first CQ", cq);
    s.wait_problem(25, "Missed a turn: the radio is not ready (AMP:TG)");
    s.wait(40, "CQ again", cq);
    s.wait(20, "third CQ", cq);
    s.wait_problem(5, "stopped transmitting (AMP:TG). Trying again");
    s.wait(20, "CQ after being cut short", cq);
    s.wait_problem(5, "did not transmit (AMP:PG-XL, READY). Trying again");
    s.wait(20, "CQ after the amplifier", cq);
    thread::sleep(Duration::from_secs(6));
    let notes = fs::read_to_string(s.folder.join("messages.txt")).unwrap();
    assert!(notes.contains("Missed a turn") && !notes.contains("switched off"), "{notes}");
}

/// Tells a copy of this test program which simulated radio to use.
const RADIO: &str = "WORKSTATION_TEST_RADIO";
const FAILURE: &str = "WORKSTATION_TEST_FAILURE";

/// This test program run again, doing just one of its "tests".
fn copy_of_self(test: &str, radio: &str) -> process::Command {
    let mut c = process::Command::new(env::current_exe().unwrap());
    c.args(["--exact", test, "--ignored", "--nocapture"]).env(RADIO, radio);
    c
}

/// A guard for tests, where the program itself is the test runner.
/// `radio` is the address, and for an Icom a space and the CI-V address.
pub fn guard(radio: String) -> std::io::Result<::guard::Guard> {
    ::guard::Guard::start_with(copy_of_self("simulation::guard_process", &radio))
}

#[test]
#[ignore = "not a test: started by the others"]
fn guard_process() {
    if let Ok(radio) = env::var(RADIO) {
        match radio.split_once(' ') {
            Some((address, civ)) => icom::run_guard(address.parse().unwrap(), civ.parse().unwrap()).unwrap(),
            None => flex::run_guard(radio.parse().unwrap()).unwrap(),
        }
    }
}

#[test]
#[ignore = "not a test: started by the others"]
fn failing_program() {
    let Ok(address) = env::var(RADIO) else { return };
    let fail = || match env::var(FAILURE).unwrap().as_str() {
        "crash" => process::abort(),
        "freeze" => {
            thread::sleep(Duration::from_secs(20));
            false
        }
        other => other == "finish",
    };
    if let Some((to, civ)) = address.split_once(' ') {
        let mut radio = icom::Radio::connect(to.parse().unwrap(), civ.parse().unwrap()).unwrap();
        assert!(radio.set_transmit(true).is_err(), "keyed without a guard");
        radio.set_guard(guard(address.clone()).unwrap());
        radio.set_transmit(true).unwrap();
        let mut work = |ms: u64| {
            for _ in 0..ms / 250 {
                assert!(radio.transmitting().unwrap()); // the guard must leave this alone
                thread::sleep(Duration::from_millis(250));
            }
        };
        work(3500);
        if fail() {
            radio.set_transmit(false).unwrap();
            thread::sleep(Duration::from_secs(4));
        } else {
            work(20_000);
        }
        return;
    }
    let address = address.parse().unwrap();
    let mut radio = flex::Radio::connect_to(address, 1).unwrap();
    assert!(radio.set_transmit(true).is_err(), "keyed without a guard");
    radio.set_guard(guard(address.to_string()).unwrap());
    radio.set_transmit(true).unwrap();
    radio.poll_for(Duration::from_millis(3500)).unwrap(); // the guard must leave this alone
    if fail() {
        radio.set_transmit(false).unwrap();
        thread::sleep(Duration::from_secs(4));
    } else {
        // "terminal closed" and "kill" come from outside
        radio.poll_for(Duration::from_secs(20)).unwrap();
    }
}

#[test]
#[ignore = "takes about ten seconds"]
#[cfg(unix)]
fn guard_unkeys_after_any_failure() {
    use std::os::unix::process::CommandExt;
    let run = |(failure, is_icom): (&'static str, bool)| {
        thread::spawn(move || {
            let shared = Arc::new(Shared::default());
            let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = tcp.local_addr().unwrap();
            let s = shared.clone();
            thread::spawn(move || {
                for c in tcp.incoming() {
                    let s = s.clone();
                    thread::spawn(move || serve(c.unwrap(), &s, Faults::default()));
                }
            });
            let icom = icom::simulated::Simulated::start(0xB6);
            let s = shared.clone();
            icom.state().on_key = Some(Box::new(move |on| s.keyed.store(on, SeqCst)));
            let radio = if is_icom { format!("{} {}", icom.address, 0xB6) } else { address.to_string() };
            let mut program = copy_of_self("simulation::failing_program", &radio);
            let mut program = program.env(FAILURE, failure).process_group(0).spawn().unwrap();
            let end = Instant::now() + Duration::from_secs(10);
            while !shared.keyed.load(SeqCst) {
                assert!(Instant::now() < end, "{failure}: never keyed");
                thread::sleep(Duration::from_millis(5));
            }
            let keyed = Instant::now();
            thread::sleep(Duration::from_millis(3400));
            assert!(shared.keyed.load(SeqCst), "{failure}: unkeyed too soon");
            let signal = |name: &str, whom: String| {
                assert!(process::Command::new("kill").args([name, "--", &whom]).status().unwrap().success());
            };
            match failure {
                // Closing a terminal signals the program's whole group, like Ctrl-C.
                // (Ctrl-C itself is ignored by programs started in the background.)
                "terminal closed" => signal("-TERM", format!("-{}", program.id())),
                "kill" => signal("-KILL", program.id().to_string()),
                _ => {}
            }
            while shared.keyed.load(SeqCst) {
                assert!(keyed.elapsed() < Duration::from_secs(9), "{failure}: LEFT TRANSMITTING");
                thread::sleep(Duration::from_millis(5));
            }
            println!("{failure}, Icom {is_icom}: unkeyed {:.2} s after keying", keyed.elapsed().as_secs_f32());
            if failure == "finish" {
                thread::sleep(Duration::from_secs(4));
                let offs = shared.commands.lock().unwrap().iter().filter(|c| *c == "xmit 0").count();
                assert_eq!(offs, usize::from(!is_icom), "the guard acted without need");
            }
            let _ = program.kill();
            let _ = program.wait();
        })
    };
    let all: Vec<_> = ["crash", "freeze", "terminal closed", "kill", "finish"].into_iter().flat_map(|f| [(f, false), (f, true)]).map(run).collect();
    all.into_iter().for_each(|t| t.join().unwrap());
}
