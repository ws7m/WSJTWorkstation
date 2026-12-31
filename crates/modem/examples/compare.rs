//! Check that our decoder helper gives exactly the decodes WSJT-X's `jt9` gives.
//!
//!   cargo run --release --example compare -- <ws-decoder> <jt9> <simulated files per mode> [wav...]
//!
//! WAV files are treated as FT8 unless their path contains "FT4".

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{env, fs, io, thread};

use modem::{Decode, DecodeRequest, Helper, Mode, STAGE_SAMPLES, synthesize};

const BATCH: usize = 5;

/// Small repeatable random number generator, so runs can be compared.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next()
    }
    fn pick(&mut self, s: &str) -> char {
        s.as_bytes()[(self.next() * s.len() as f64) as usize] as char
    }
    fn noise(&mut self) -> f64 {
        (-2.0 * (1.0 - self.next()).ln()).sqrt() * (std::f64::consts::TAU * self.next()).cos()
    }
    fn call(&mut self) -> String {
        const L: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        [self.pick("KWN"), self.pick("ABCDEFGHIJ"), self.pick("0123456789"), self.pick(L), self.pick(L), self.pick(L)]
            .iter()
            .collect()
    }
    fn message(&mut self) -> String {
        let grid: String = [self.pick("DEF"), self.pick("LMN"), self.pick("0123456789"), self.pick("0123456789")]
            .iter()
            .collect();
        let (a, b) = (self.call(), self.call());
        match (self.next() * 5.0) as u32 {
            0 => format!("CQ {a} {grid}"),
            1 => format!("CQ POTA {a} {grid}"),
            2 => format!("{a} {b} {grid}"),
            3 => format!("{a} {b} R-{:02}", self.range(1.0, 24.0) as u32),
            _ => format!("{a} {b} RR73"),
        }
    }
}

struct Recording {
    path: PathBuf,
    sent: HashSet<String>,
}

/// A crowded band: many stations at random levels, times and frequencies in noise.
fn simulate(helper: &Path, dir: &Path, mode: Mode, index: usize) -> io::Result<Recording> {
    let mut rng = Rng(index as u64 * 1_000_003 + mode.period_ms() as u64);
    let work = dir.join(format!("enc-{}-{index}", mode.name()));
    fs::create_dir_all(&work)?;
    let mut enc = Helper::start(helper, &work)?;
    let (len, count) = if mode == Mode::Ft8 { (180_000, 25) } else { (72_576, 12) };
    let mut audio: Vec<f64> = (0..len).map(|_| rng.noise()).collect();
    let mut sent = HashSet::new();
    for _ in 0..count {
        let message = rng.message();
        let e = enc.encode(mode, &message)?;
        assert_eq!(e.sent, message);
        let wave = synthesize(mode, &e.tones, rng.range(300.0, 2900.0), 12_000);
        // SNR is defined in a 2500 Hz bandwidth.
        let level = (2.0f64 * 2500.0 / 6000.0).sqrt() * 10f64.powf(rng.range(-22.0, 5.0) / 20.0);
        let start = ((0.5 + rng.range(-0.4, 0.8)) * 12_000.0) as usize;
        for (a, w) in audio[start..].iter_mut().zip(&wave) {
            *a += level * f64::from(*w);
        }
        sent.insert(message);
    }
    let sec = index * mode.period_ms() as usize / 1000;
    let path = dir.join(format!("{}_{:02}{:02}{:02}.wav", mode.name(), sec / 3600, sec / 60 % 60, sec % 60));
    let samples: Vec<i16> = audio.iter().map(|v| (v * 100.0) as i16).collect();
    write_wav(&path, &samples)?;
    Ok(Recording { path, sent })
}

fn write_wav(path: &Path, samples: &[i16]) -> io::Result<()> {
    let bytes = samples.len() as u32 * 2;
    let mut b = Vec::new();
    b.extend(b"RIFF");
    b.extend((36 + bytes).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    for v in [1u16, 1] {
        b.extend(v.to_le_bytes());
    }
    b.extend(12_000u32.to_le_bytes());
    b.extend(24_000u32.to_le_bytes());
    for v in [2u16, 16] {
        b.extend(v.to_le_bytes());
    }
    b.extend(b"data");
    b.extend(bytes.to_le_bytes());
    b.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    fs::write(path, b)
}

fn read_wav(path: &Path) -> io::Result<Vec<i16>> {
    let b = fs::read(path)?;
    let mut at = 12;
    while at + 8 <= b.len() {
        let size = u32::from_le_bytes(b[at + 4..at + 8].try_into().unwrap()) as usize;
        if &b[at..at + 4] == b"data" {
            let end = (at + 8 + size).min(b.len());
            return Ok(b[at + 8..end].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect());
        }
        at += 8 + size + size % 2;
    }
    Err(io::Error::other("no audio in WAV file"))
}

struct Outcome {
    reference: Vec<String>,
    ours: Vec<String>,
    jt9_time: Duration,
    our_time: Duration,
    last_pass: Duration,
}

/// Decode the same files in one run of each program, so both build up the same history.
fn run(helper: &Path, jt9: &Path, work: &Path, mode: Mode, files: &[Recording]) -> io::Result<Outcome> {
    let (a, b) = (work.join("jt9"), work.join("ours"));
    fs::create_dir_all(&a)?;
    fs::create_dir_all(&b)?;
    let t = Instant::now();
    let out = Command::new(jt9)
        .args([if mode == Mode::Ft8 { "-8" } else { "-5" }, "-d", "3", "-a", ".", "-t", "."])
        .args(files.iter().map(|f| &f.path))
        .current_dir(&a)
        .output()?;
    let jt9_time = t.elapsed();
    if !out.status.success() {
        return Err(io::Error::other(format!("jt9 failed: {}", String::from_utf8_lossy(&out.stderr))));
    }
    let reference = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('<'))
        .map(|l| l.trim_end().to_string())
        .collect();

    let t = Instant::now();
    let mut h = Helper::start(helper, &b)?;
    let mut ours = Vec::new();
    let mut last_pass = Duration::ZERO;
    for f in files {
        let audio = read_wav(&f.path)?;
        let stem = f.path.file_stem().unwrap().to_string_lossy();
        let utc = stem.rsplit('_').next().and_then(|s| s.parse().ok()).unwrap_or(0);
        for &stage in mode.decode_stages() {
            // The same settings jt9 uses when it reads a file.
            let mut req = DecodeRequest::new(mode, utc, stage);
            req.my_call = "K1ABC".into();
            req.his_call = "W9XYZ".into();
            req.his_grid = "EN37".into();
            req.ap_width_hz = 75;
            req.from_file = true;
            let t = Instant::now();
            ours.extend(h.decode_lines(&req, &audio[..audio.len().min(stage as usize * STAGE_SAMPLES)])?);
            last_pass = last_pass.max(t.elapsed());
        }
    }
    Ok(Outcome { reference, ours, jt9_time, our_time: t.elapsed(), last_pass })
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [helper, jt9, count, wavs @ ..] = args.as_slice() else {
        eprintln!("usage: compare <ws-decoder> <jt9> <simulated files per mode> [wav...]");
        std::process::exit(2);
    };
    let (helper, jt9) = (&fs::canonicalize(helper)?, &fs::canonicalize(jt9)?);
    let count: usize = count.parse().map_err(io::Error::other)?;
    let dir = &env::temp_dir().join(format!("ws-compare-{}", std::process::id()));
    fs::create_dir_all(dir)?;

    let mut jobs: Vec<(Mode, Vec<Recording>)> = Vec::new();
    for w in wavs {
        let mode = if w.contains("FT4") { Mode::Ft4 } else { Mode::Ft8 };
        jobs.push((mode, vec![Recording { path: fs::canonicalize(w)?, sent: HashSet::new() }]));
    }
    for mode in [Mode::Ft8, Mode::Ft4] {
        let mut made = thread::scope(|s| {
            let all: Vec<_> = (0..count).map(|i| s.spawn(move || simulate(helper, dir, mode, i))).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect::<io::Result<Vec<_>>>()
        })?;
        while !made.is_empty() {
            let rest = made.split_off(made.len().min(BATCH));
            jobs.push((mode, std::mem::replace(&mut made, rest)));
        }
    }

    // A few batches at a time, so timing isn't distorted by an overloaded computer.
    let lanes = (thread::available_parallelism()?.get() / 3).max(1);
    let mut all_same = true;
    for (g, group) in jobs.chunks(lanes).enumerate() {
        let results = thread::scope(|s| {
            let running: Vec<_> = group
                .iter()
                .enumerate()
                .map(|(i, (mode, files))| {
                    let work = dir.join(format!("run-{g}-{i}"));
                    s.spawn(move || run(helper, jt9, &work, *mode, files))
                })
                .collect();
            running.into_iter().map(|t| t.join().unwrap()).collect::<io::Result<Vec<_>>>()
        })?;
        for ((mode, files), r) in group.iter().zip(results) {
            let same = r.reference == r.ours;
            all_same &= same;
            print!(
                "{} {} {} x{}: jt9 {}, ours {}; {:.1} s / {:.1} s, slowest pass {:.2} s",
                if same { "same" } else { "DIFF" },
                mode.name(),
                files[0].path.file_name().unwrap().to_string_lossy(),
                files.len(),
                r.reference.len(),
                r.ours.len(),
                r.jt9_time.as_secs_f32(),
                r.our_time.as_secs_f32(),
                r.last_pass.as_secs_f32()
            );
            let sent: HashSet<&String> = files.iter().flat_map(|f| &f.sent).collect();
            if !sent.is_empty() {
                let got: HashSet<String> = r.ours.iter().filter_map(|l| Decode::parse(l)).map(|d| d.message).collect();
                let hits = got.iter().filter(|m| sent.contains(m)).count();
                print!("; {hits} of {} sent, {} false", sent.len(), got.len() - hits);
            }
            println!();
            if !same {
                for l in r.reference.iter().filter(|l| !r.ours.contains(l)) {
                    println!("   only jt9:  {l}");
                }
                for l in r.ours.iter().filter(|l| !r.reference.contains(l)) {
                    println!("   only ours: {l}");
                }
            }
        }
    }
    fs::remove_dir_all(dir)?;
    println!("{}", if all_same { "ALL SAME" } else { "DIFFERENCES FOUND" });
    std::process::exit(i32::from(!all_same));
}
