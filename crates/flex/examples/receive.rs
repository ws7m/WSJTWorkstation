//! Receive DAX audio from a Flex and decode it. Never transmits. Except
//! with own-session, it changes nothing; a slice must already have a DAX channel.
//!
//!   receive audio                          check the audio stream for 5 seconds
//!   receive own-session                    the same, with no other radio program open; makes a slice
//!   receive ft8|ft4 <ws-decoder> <periods>  decode live, on a slice tuned to FT8 or FT4

use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io, thread};

use flex::{AudioSocket, DAX_RATE, Halver, Radio, parse_audio};
use modem::{DecodeRequest, Helper, Mode, STAGE_SAMPLES};

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut radio = Radio::find()?;
    println!("radio at {}", radio.ip());
    if args.iter().any(|a| a == "own-session") {
        if !radio.state.gui_clients.is_empty() {
            return Err(io::Error::other("another radio program is open; close it first"));
        }
        radio.start_own_session("", 14_074_000)?;
        println!("no other program is open; started our own receiver");
    }
    let slice = radio
        .state
        .slices
        .values()
        .find(|s| !matches!(s.get("dax"), "" | "0"))
        .cloned()
        .ok_or_else(|| io::Error::other("no slice has a DAX channel; set one in SmartSDR"))?;
    println!("slice {} at {} MHz {}, DAX {}", slice.get("index_letter"), slice.get("RF_frequency"), slice.get("mode"), slice.get("dax"));
    let stream = radio.start_receive_audio(slice.get("dax").parse().map_err(io::Error::other)?)?;
    println!("stream 0x{stream:08X}");
    let socket = radio.audio_socket()?;
    // Keep reading status, so the radio never finds us unresponsive.
    thread::spawn(move || while radio.poll(Duration::from_millis(200)).is_ok() {});

    let mode = match args.first().map(String::as_str) {
        Some("ft8") => Mode::Ft8,
        Some("ft4") => Mode::Ft4,
        _ => return check_audio(&socket, stream),
    };
    let [_, helper, periods] = args.as_slice() else {
        return Err(io::Error::other("usage: receive ft8|ft4 <ws-decoder> <periods>"));
    };
    decode_live(socket, stream, mode, helper, periods.parse().map_err(io::Error::other)?)
}

fn check_audio(socket: &AudioSocket, stream: u32) -> io::Result<()> {
    let mut buf = [0u8; 9000];
    let (mut packets, mut samples, mut lost, mut other) = (0u32, 0usize, 0u32, 0u32);
    let (mut power, mut peak) = (0f64, 0f32);
    let mut last: Option<u8> = None;
    let mut size = 0;
    let mut start = None;
    while start.is_none_or(|t: Instant| t.elapsed() < Duration::from_secs(5)) {
        let n = socket.receive(&mut buf, Duration::from_secs(2))?;
        let Some(p) = parse_audio(&buf[..n]).filter(|p| p.stream == stream) else {
            other += 1;
            if other > 1000 {
                return Err(io::Error::other("only unknown packets are arriving"));
            }
            continue;
        };
        if start.is_none() {
            start = Some(Instant::now()); // the first packet only starts the clock
            last = Some(p.sequence);
            continue;
        }
        if let Some(l) = last {
            lost += u32::from(p.sequence.wrapping_sub(l + 1) & 15);
        }
        last = Some(p.sequence);
        packets += 1;
        size = n;
        samples += p.samples.len();
        for s in p.samples {
            power += f64::from(s * s);
            peak = peak.max(s.abs());
        }
    }
    let rate = samples as f64 / start.unwrap().elapsed().as_secs_f64();
    println!("{packets} packets of {size} bytes, {lost} lost, {other} other");
    println!("{rate:.0} samples/s (expected {DAX_RATE}), rms {:.1} dBFS, peak {peak:.4}", 10.0 * (power / samples as f64).log10());
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64
}

fn decode_live(socket: AudioSocket, stream: u32, mode: Mode, helper: &str, periods: usize) -> io::Result<()> {
    let work = env::temp_dir().join(format!("ws-live-{}", std::process::id()));
    fs::create_dir_all(&work)?;
    let mut decoder = Helper::start(&fs::canonicalize(helper)?, &work)?;
    let (tx, rx) = mpsc::channel::<(u64, Vec<f32>)>();
    thread::spawn(move || {
        let mut buf = [0u8; 9000];
        while let Ok(n) = socket.receive(&mut buf, Duration::from_secs(2)) {
            if let Some(p) = parse_audio(&buf[..n]).filter(|p| p.stream == stream) {
                // Note the arrival time now: decoding can delay the other end.
                if tx.send((now_ms(), p.samples)).is_err() {
                    return;
                }
            }
        }
    });

    let period = u64::from(mode.period_ms());
    let first = now_ms() / period + 1;
    println!("waiting for the next {} period", mode.name());
    let mut halver = Halver::default();
    let mut audio: Vec<i16> = Vec::new();
    let mut current = 0;
    let mut stages = mode.decode_stages().iter();
    let mut next = stages.next();
    loop {
        let (arrived, samples) = rx.recv_timeout(Duration::from_secs(3)).map_err(io::Error::other)?;
        let samples = halver.process(&samples);
        let now = arrived / period;
        if now != current {
            current = now;
            audio.clear();
            stages = mode.decode_stages().iter();
            next = stages.next();
        }
        if now < first {
            continue;
        }
        if now >= first + periods as u64 {
            drop(decoder);
            return fs::remove_dir_all(&work);
        }
        audio.extend(samples.iter().map(|s| (s * 32767.0).clamp(-32768.0, 32767.0) as i16));
        let Some(&stage) = next.filter(|s| audio.len() >= **s as usize * STAGE_SAMPLES) else { continue };
        next = stages.next();
        let sec = now * period / 1000 % 86_400;
        let utc = (sec / 3600 * 10_000 + sec / 60 % 60 * 100 + sec % 60) as u32;
        let t = Instant::now();
        let found = decoder.decode(&DecodeRequest::new(mode, utc, stage), &audio[..stage as usize * STAGE_SAMPLES])?;
        println!("-- pass {stage}: {} decodes in {:.2} s", found.len(), t.elapsed().as_secs_f32());
        for d in found {
            println!("{:06} {:4} {:5.1} {:5}  {}", d.utc, d.snr_db, d.dt_s, d.freq_hz, d.message);
        }
    }
}
