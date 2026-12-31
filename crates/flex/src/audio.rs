use std::f32::consts::PI;

/// Converts 24 kHz audio to the 12 kHz the decoders need, filtering out
/// everything that would fold back into the result.
pub struct Halver {
    taps: Vec<f32>,
    history: Vec<f32>,
    skip: bool,
}

impl Default for Halver {
    fn default() -> Self {
        // Low-pass at 5.4 kHz: flat to about 5 kHz, well down by 6 kHz.
        const N: usize = 129;
        let mid = (N / 2) as f32;
        let fc = 5400.0 / crate::DAX_RATE as f32;
        let mut taps: Vec<f32> = (0..N)
            .map(|i| {
                let x = i as f32 - mid;
                let sinc = if x == 0.0 { 2.0 * fc } else { (2.0 * PI * fc * x).sin() / (PI * x) };
                let w = 2.0 * PI * i as f32 / (N - 1) as f32;
                sinc * (0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos())
            })
            .collect();
        let sum: f32 = taps.iter().sum();
        taps.iter_mut().for_each(|t| *t /= sum);
        Halver { history: vec![0.0; N - 1], taps, skip: false }
    }
}

impl Halver {
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let keep = self.taps.len() - 1;
        self.history.extend_from_slice(input);
        let mut out = Vec::with_capacity(input.len() / 2 + 1);
        for window in self.history.windows(self.taps.len()) {
            if !self.skip {
                out.push(window.iter().zip(&self.taps).map(|(a, b)| a * b).sum());
            }
            self.skip = !self.skip;
        }
        self.history.drain(..self.history.len() - keep);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn level_after(freq: f32) -> f32 {
        let x: Vec<f32> = (0..24_000).map(|i| (2.0 * PI * freq * i as f32 / 24_000.0).sin()).collect();
        let mut h = Halver::default();
        // Uneven pieces, to check that joins are seamless.
        let out: Vec<f32> = x.chunks(127).flat_map(|c| h.process(c)).collect();
        assert_eq!(out.len(), 12_000);
        // Average power, as an equivalent peak level.
        (2.0 * out[200..].iter().map(|v| v * v).sum::<f32>() / (out.len() - 200) as f32).sqrt()
    }

    #[test]
    fn passes_wanted_audio_and_blocks_aliases() {
        for f in [200.0, 1500.0, 4500.0] {
            assert!((level_after(f) - 1.0).abs() < 0.02, "{f}: {}", level_after(f));
        }
        for f in [6500.0, 9000.0, 11_000.0] {
            assert!(level_after(f) < 0.001, "{f}: {}", level_after(f));
        }
    }
}
