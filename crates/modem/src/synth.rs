use std::f64::consts::{LN_2, PI, TAU};

use crate::Mode;

unsafe extern "C" {
    // From the C math library, which Rust programs already link.
    safe fn erf(x: f64) -> f64;
}

/// Turn tones into audio between -1 and 1, matching WSJT-X's own waveforms.
///
/// FT8 and FT4 use smoothed frequency changes to keep the signal narrow. FT4
/// audio has one extra symbol at each end for its ramp up and down.
pub fn synthesize(mode: Mode, tones: &[u8], freq_hz: f64, sample_rate: u32) -> Vec<f32> {
    let rate = f64::from(sample_rate);
    let nsps = (mode.symbol_seconds() * rate).round() as usize;
    let nsym = tones.len();
    let (Some(&first), Some(&last)) = (tones.first(), tones.last()) else {
        return Vec::new();
    };

    // Phase step per sample, with one spare symbol before and after.
    let spacing = TAU / nsps as f64;
    let mut dphi = vec![TAU * freq_hz / rate; (nsym + 2) * nsps];
    let bt = match mode {
        Mode::Ft8 => Some(2.0),
        Mode::Ft4 => Some(1.0),
        Mode::Wspr => None,
    };
    if let Some(bt) = bt {
        let c = PI * (2.0 / LN_2).sqrt() * bt;
        let pulse: Vec<f64> = (1..=3 * nsps)
            .map(|i| {
                let t = (i as f64 - 1.5 * nsps as f64) / nsps as f64;
                0.5 * (erf(c * (t + 0.5)) - erf(c * (t - 0.5))) * spacing
            })
            .collect();
        let mut add = |at: usize, part: &[f64], tone: u8| {
            for (d, p) in dphi[at..].iter_mut().zip(part) {
                *d += p * f64::from(tone);
            }
        };
        for (j, &tone) in tones.iter().enumerate() {
            add(j * nsps, &pulse, tone);
        }
        if mode == Mode::Ft8 {
            // Hold the end tones so the signal starts and stops on frequency.
            add(0, &pulse[nsps..], first);
            add(nsym * nsps, &pulse[..2 * nsps], last);
        }
    } else {
        for (j, &tone) in tones.iter().enumerate() {
            for d in &mut dphi[(j + 1) * nsps..(j + 2) * nsps] {
                *d += spacing * f64::from(tone);
            }
        }
    }

    let (steps, ramp) = match mode {
        Mode::Ft4 => (&dphi[..], nsps),
        _ => (&dphi[nsps..(nsym + 1) * nsps], nsps / 8),
    };
    let mut phase = 0.0f64;
    let mut out: Vec<f32> = steps
        .iter()
        .map(|step| {
            let v = phase.sin();
            phase = (phase + step) % TAU;
            v as f32
        })
        .collect();
    let n = out.len();
    for i in 0..ramp {
        let x = PI * i as f64 / ramp as f64;
        out[i] *= ((1.0 - x.cos()) / 2.0) as f32;
        out[n - ramp + i] *= ((1.0 + x.cos()) / 2.0) as f32;
    }
    out
}

/// Add several signals and scale the sum so its peak is at most 1.
///
/// Scaling, not clipping, keeps the result clean, but each signal gets weaker
/// as more are added.
pub fn mix(signals: &[Vec<f32>]) -> Vec<f32> {
    let n = signals.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = vec![0f32; n];
    for s in signals {
        for (o, v) in out.iter_mut().zip(s) {
            *o += v;
        }
    }
    let peak = out.iter().fold(0f32, |m, v| m.max(v.abs()));
    if peak > 1.0 {
        out.iter_mut().for_each(|v| *v /= peak);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_match_the_protocols() {
        let secs = |m, n| synthesize(m, &vec![1; n], 1500.0, 48_000).len() as f64 / 48_000.0;
        assert_eq!(secs(Mode::Ft8, 79), 12.64);
        assert_eq!(secs(Mode::Ft4, 103), 5.04);
        assert!((secs(Mode::Wspr, 162) - 110.592).abs() < 1e-9);
        assert!(synthesize(Mode::Ft8, &[], 1500.0, 48_000).is_empty());
    }

    #[test]
    fn mix_never_exceeds_full_scale() {
        let s: Vec<_> = (0..3u8)
            .map(|i| synthesize(Mode::Ft8, &[i; 79], 1000.0 + 60.0 * f64::from(i), 12_000))
            .collect();
        let peak = mix(&s).iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak <= 1.0 && peak > 0.99, "{peak}");
    }
}
