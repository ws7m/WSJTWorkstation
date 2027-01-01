//! Sends one transmission's audio to the radio at the right moment.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use modem::Mode;

/// Leaves the radio a little below full scale.
const LEVEL: f32 = 0.9;

/// How far into its period a signal starts: the point that receivers show as a
/// time offset of zero. WSJT-X starts FT4 0.2 s earlier to make up for sound
/// card delay, which network audio does not have.
pub fn start_delay_ms(mode: Mode) -> u64 {
    match mode {
        Mode::Ft4 | Mode::Ft8 => 500,
        Mode::Wspr => 1000,
    }
}

/// How a radio takes its audio.
#[derive(Clone, Copy)]
pub struct Pace {
    /// Samples per second.
    pub rate: u32,
    /// Samples to send at a time.
    pub chunk: usize,
    /// Audio is sent this far ahead, to ride out small delays.
    pub lead: Duration,
    /// Time the radio needs to play the last of it.
    pub tail: Duration,
}

/// A transmission in progress. Dropping it stops the audio.
pub struct Sending {
    pub began: Instant,
    /// Never transmit past this moment.
    pub limit: Instant,
    /// The radio has reported that it is transmitting.
    pub confirmed: bool,
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Add signals of equal strength together. The peak stays the same, so each of
/// two gets about a quarter of the peak power, and each of three a ninth.
pub fn combine(signals: Vec<Vec<f32>>) -> Vec<f32> {
    let mut sum = vec![0.0; signals.iter().map(Vec::len).max().unwrap_or(0)];
    for s in &signals {
        sum.iter_mut().zip(s).for_each(|(a, b)| *a += b);
    }
    if signals.len() > 1 {
        let peak = sum.iter().fold(0.0f32, |p, s| p.max(s.abs())).max(1.0);
        sum.iter_mut().for_each(|s| *s /= peak);
    }
    sum
}

/// Fit a signal to the clock: add silence if it starts `wait_ms` from now, or
/// leave out the part that should already have been sent.
fn align(mut signal: Vec<f32>, wait_ms: i64, pace: Pace) -> Vec<f32> {
    let samples = (wait_ms.unsigned_abs() * u64::from(pace.rate) / 1000) as usize;
    signal.iter_mut().for_each(|s| *s *= LEVEL);
    if wait_ms >= 0 {
        signal.splice(0..0, std::iter::repeat_n(0.0, samples));
    } else {
        signal.drain(..samples.min(signal.len()));
        // Fade in, since a sudden start would splatter.
        let fade = signal.len().min(pace.rate as usize / 100);
        for (i, s) in signal[..fade].iter_mut().enumerate() {
            *s *= i as f32 / fade as f32;
        }
    }
    signal.resize(signal.len().next_multiple_of(pace.chunk), 0.0);
    signal
}

/// Start sending, by giving each piece of audio to `give` in time. The radio
/// must already be keyed.
pub fn send(pace: Pace, signal: Vec<f32>, wait_ms: i64, mut give: impl FnMut(&[f32]) -> io::Result<()> + Send + 'static) -> Sending {
    let audio = align(signal, wait_ms, pace);
    let began = Instant::now();
    let length = Duration::from_secs_f64(audio.len() as f64 / f64::from(pace.rate));
    let sending = Sending {
        began,
        limit: began + length + pace.tail + Duration::from_secs(1),
        confirmed: false,
        stop: Arc::default(),
        done: Arc::default(),
    };
    let (stop, done) = (sending.stop.clone(), sending.done.clone());
    thread::spawn(move || {
        for (n, samples) in audio.chunks(pace.chunk).enumerate() {
            let due = Duration::from_secs_f64((n * pace.chunk) as f64 / f64::from(pace.rate));
            thread::sleep((began + due).saturating_duration_since(Instant::now() + pace.lead));
            if stop.load(Ordering::Relaxed) || give(samples).is_err() {
                break;
            }
        }
        if !stop.load(Ordering::Relaxed) {
            // Let the radio play what it has.
            thread::sleep((began + length + pace.tail).saturating_duration_since(Instant::now()));
        }
        done.store(true, Ordering::Relaxed);
    });
    sending
}

impl Sending {
    pub fn done(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flex::DAX_RATE;

    #[test]
    fn combines_equally_without_clipping() {
        let tones: Vec<Vec<f32>> =
            [700.0, 1500.0, 2300.0].map(|hz| modem::synthesize(Mode::Ft8, &[3; 79], hz, DAX_RATE)).into();
        let sum = combine(tones.clone());
        let peak = sum.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!((0.99..=1.0).contains(&peak), "{peak}");
        // The strength of each signal within the sum.
        for t in &tones {
            let level = sum.iter().zip(t).map(|(a, b)| a * b).sum::<f32>() / t.iter().map(|b| b * b).sum::<f32>();
            assert!((0.32..0.40).contains(&level), "{level}");
        }
        assert_eq!(combine(vec![tones[0].clone()]), tones[0]);
    }

    #[test]
    fn aligns_with_the_clock() {
        let pace = Pace { rate: DAX_RATE, chunk: 128, lead: Duration::ZERO, tail: Duration::ZERO };
        let early = align(vec![1.0; 2400], 100, pace);
        assert_eq!(early.iter().position(|s| *s > 0.0), Some(2400));
        assert_eq!(early.len(), 4864); // whole packets
        let late = align(vec![1.0; 24_000], -500, pace);
        assert_eq!(late.len(), 12_032);
        assert!(late[0] == 0.0 && late[1] < 0.01 && late[300] == LEVEL);
        assert!(align(vec![1.0; 100], -500, pace).is_empty());
    }
}
