//! TRANSMITS. Sends one 5-second two-tone test signal through DAX.
//! Use a dummy load. The slice, mode and power must already be set in SmartSDR.
//!
//!   transmit_test                          check settings and audio selection
//!   transmit_test --dummy-load-connected   transmit
//!   transmit_test --dummy-load-connected --crash
//!       transmit, crash after one second, and see whether the guard stops the radio
use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{env, io};

use flex::{DAX_RATE, FRAMES_PER_PACKET, Guard, Radio, audio_packet, parse_meters};

/// Refuse to run above this power setting.
const MAX_POWER: u32 = 10;
const SECONDS: u64 = 5;

/// Unkeys the radio however the program leaves this scope.
struct Keyed<'a>(&'a mut Radio);

impl Drop for Keyed<'_> {
    fn drop(&mut self) {
        for _ in 0..3 {
            match self.0.set_transmit(false) {
                Ok(()) => return println!("transmitter off"),
                Err(e) => eprintln!("COULD NOT UNKEY, STOP THE RADIO BY HAND: {e}"),
            }
        }
    }
}

/// Run a copy of this program that crashes while transmitting, then watch the radio.
fn crash_test() -> io::Result<()> {
    let status = Command::new(env::current_exe()?).args(["--dummy-load-connected", "--crash-now"]).status()?;
    let crashed = Instant::now();
    let mut radio = Radio::find()?;
    if status.code().is_some() {
        radio.set_transmit(false)?;
        return Err(io::Error::other("the copy stopped before the crash, so this shows nothing"));
    }
    let transmitting = |r: &Radio| r.state.interlock.get("state").is_some_and(|s| s == "TRANSMITTING");
    println!("the copy crashed; watching the radio");
    while transmitting(&radio) && crashed.elapsed() < Duration::from_secs(5) {
        radio.poll(Duration::from_millis(50))?;
    }
    if transmitting(&radio) {
        println!("RESULT: STILL TRANSMITTING 5 seconds after the crash. Turning it off now.");
        for _ in 0..3 {
            let _ = radio.set_transmit(false);
            radio.poll_for(Duration::from_millis(500))?;
            if !transmitting(&radio) {
                println!("transmitter off");
                return Ok(());
            }
        }
        println!("COULD NOT UNKEY, STOP THE RADIO BY HAND");
    } else {
        println!("RESULT: the radio was stopped within {:.1} seconds", crashed.elapsed().as_secs_f32());
    }
    Ok(())
}

fn main() -> io::Result<()> {
    flex::run_if_guard();
    let has = |flag: &str| env::args().any(|a| a == flag);
    if has("--dummy-load-connected") && has("--crash") {
        return crash_test();
    }
    let refuse = |why: String| Err(io::Error::other(why));
    let mut radio = Radio::find()?;
    let find_slice = |r: &Radio| r.state.slices.values().find(|s| s.is_on("tx")).cloned();
    let slice = find_slice(&radio).ok_or_else(|| io::Error::other("no transmit slice"))?;
    // Join the program that owns the slice, to see and use its transmit settings.
    radio.join(slice.get("client_handle"))?;
    let slice = find_slice(&radio).ok_or_else(|| io::Error::other("no transmit slice"))?;
    let setting = |key: &str| radio.state.transmit.get(key).cloned().unwrap_or("unknown".into());
    let power = setting("rfpower");
    println!("{} MHz {} on {}, RF power {power}, transmit DAX {}", slice.get("RF_frequency"), slice.get("mode"),
        slice.get("txant"), setting("dax"));
    if slice.get("mode") != "DIGU" {
        return refuse("set the slice to DIGU first".into());
    }
    if power.parse::<u32>().map_or(true, |p| p > MAX_POWER) {
        return refuse(format!("the radio reports RF power {power}; set it to {MAX_POWER} or less first"));
    }
    if setting("dax") != "1" {
        return refuse("turn on DAX for transmit first".into());
    }
    let stream = radio.start_transmit_audio()?;
    println!("the radio selected our transmit audio");
    if !has("--dummy-load-connected") {
        println!("Settings are fine. Nothing was transmitted.");
        println!("To transmit for {SECONDS} seconds, connect a dummy load and add --dummy-load-connected");
        return Ok(());
    }
    if power == "0" {
        println!("note: power is 0, so expect no output; 1 to {MAX_POWER} gives a visible signal");
    }
    let meters = radio.start_transmit_meters()?;
    let mut peaks: HashMap<String, f32> = HashMap::new();
    let mut buf = [0u8; 9000];
    let socket = radio.audio_socket()?;

    let step = std::f32::consts::TAU / DAX_RATE as f32;
    let packets = SECONDS * u64::from(DAX_RATE) / FRAMES_PER_PACKET as u64;
    radio.set_guard(Guard::start(radio.address())?);
    println!("transmitting for {SECONDS} seconds");
    let keyed = Keyed(&mut radio);
    keyed.0.set_transmit(true)?;
    let start = Instant::now();
    for n in 0..packets {
        let samples: Vec<f32> = (0..FRAMES_PER_PACKET as u64)
            .map(|i| {
                let t = ((n * FRAMES_PER_PACKET as u64 + i) % u64::from(DAX_RATE)) as f32;
                0.25 * ((1000.0 * step * t).sin() + (1060.0 * step * t).sin())
            })
            .collect();
        socket.send(&audio_packet(stream, (n % 16) as u8, &samples))?;
        let due = Duration::from_secs_f64((n + 1) as f64 * FRAMES_PER_PACKET as f64 / f64::from(DAX_RATE));
        if n % 100 == 99 {
            keyed.0.poll(Duration::from_millis(1))?; // tells the guard we are alive
        }
        if has("--crash-now") && n == u64::from(DAX_RATE) / FRAMES_PER_PACKET as u64 {
            keyed.0.poll(Duration::from_millis(1))?;
            println!("radio state: {}, crashing now", keyed.0.state.interlock.get("state").map_or("unknown", String::as_str));
            std::process::abort();
        }
        if n == packets / 2 {
            keyed.0.poll(Duration::from_millis(1))?;
            println!("radio state: {}", keyed.0.state.interlock.get("state").map_or("unknown", String::as_str));
        }
        // Read meters until the next packet is due.
        while let Some(left) = due.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) {
            let size = match socket.receive(&mut buf, left) {
                Ok(size) => size,
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                Err(e) => return Err(e),
            };
            for (id, value) in parse_meters(&buf[..size]).unwrap_or_default() {
                if let Some(name) = meters.get(&id) {
                    let peak = peaks.entry(name.clone()).or_insert(value);
                    *peak = peak.max(value);
                }
            }
        }
    }
    drop(keyed);
    println!("highest meter readings while transmitting:");
    for (name, what) in [("SC_MIC", "audio in"), ("ALC", "after ALC"), ("GAIN", "after gain")] {
        println!("  {what:<12} {}", peaks.get(name).map_or("none".into(), |v| format!("{v:.1} dBFS")));
    }
    let watts = peaks.get("FWDPWR").map(|dbm| 10f32.powf((dbm - 30.0) / 10.0));
    println!("  {:<12} {}", "power", watts.map_or("none".into(), |w| format!("{w:.2} W")));
    println!("  {:<12} {}", "SWR", peaks.get("SWR").map_or("none".into(), |v| format!("{v:.2}")));
    Ok(())
}
