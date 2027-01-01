//! Audio spectrum for the waterfall.

use std::sync::Arc;

use rustfft::{Fft, FftPlanner, num_complex::Complex};

const SIZE: usize = 4096;
/// New rows per second is 12000 / STEP.
const STEP: usize = 2048;
/// Highest audio frequency shown.
pub const MAX_HZ: f32 = 4000.0;
/// Values in each row; the first is 0 Hz.
pub const BINS: usize = (MAX_HZ as usize * SIZE) / modem::DECODE_RATE as usize + 1;

fn bin(hz: f32) -> usize {
    (hz / MAX_HZ * (BINS - 1) as f32) as usize
}

pub struct Spectrum {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    audio: Vec<f32>,
    /// Noise level, followed slowly so the picture does not flicker.
    floor: Option<f32>,
}

impl Default for Spectrum {
    fn default() -> Self {
        let window = (0..SIZE)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / SIZE as f32).cos())
            .collect();
        Spectrum { fft: FftPlanner::new().plan_fft_forward(SIZE), window, audio: Vec::new(), floor: None }
    }
}

impl Spectrum {
    /// Forget audio not yet shown, when the next audio does not follow it.
    pub fn pause(&mut self) {
        self.audio.clear();
    }

    /// Add 12 kHz audio. Returns finished rows, in dB above the noise.
    pub fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.audio.extend_from_slice(samples);
        let mut rows = Vec::new();
        while self.audio.len() >= SIZE {
            let mut buf: Vec<_> =
                self.audio.iter().zip(&self.window).map(|(a, w)| Complex::new(a * w, 0.0)).collect();
            self.fft.process(&mut buf);
            let mut row: Vec<f32> = buf[..BINS].iter().map(|c| 10.0 * (c.norm_sqr() + 1e-12).log10()).collect();
            // Measure noise only where every receive filter passes audio. On a
            // busy band most of that is signal, so take a low percentile.
            let mut inside = row[bin(300.0)..bin(2700.0)].to_vec();
            let quarter = inside.len() / 4;
            let now = *inside.select_nth_unstable_by(quarter, f32::total_cmp).1;
            let floor = self.floor.map_or(now, |f| f + (now - f) * 0.05);
            self.floor = Some(floor);
            row.iter_mut().for_each(|v| *v -= floor);
            rows.push(row);
            self.audio.drain(..STEP);
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_a_tone_at_its_frequency() {
        let hz = 1500.0;
        let tone: Vec<f32> = (0..SIZE)
            .map(|i| 0.1 * (std::f32::consts::TAU * hz * i as f32 / modem::DECODE_RATE as f32).sin())
            .collect();
        let rows = Spectrum::default().push(&tone);
        assert_eq!(rows.len(), 1);
        let top = (0..BINS).max_by(|a, b| rows[0][*a].total_cmp(&rows[0][*b])).unwrap();
        assert!((top as f32 / (BINS - 1) as f32 * MAX_HZ - hz).abs() < 3.0);
        assert!(rows[0][top] > 60.0);
    }
}
