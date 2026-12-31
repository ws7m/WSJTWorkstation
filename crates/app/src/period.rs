//! Cuts continuous audio into transmit/receive periods for the decoder.

use modem::{Mode, STAGE_SAMPLES};

/// Audio for one decoder pass.
pub struct Job {
    pub mode: Mode,
    pub dial_hz: u64,
    /// Start of the period, Unix time in milliseconds.
    pub start_ms: u64,
    pub stage: u32,
    pub audio: Vec<i16>,
}

pub struct Periods {
    mode: Mode,
    dial_hz: u64,
    start_ms: u64,
    last_ms: u64,
    audio: Vec<i16>,
    next_stage: usize,
    /// Audio for this period is incomplete or mixed, so wait for the next one.
    skip: bool,
}

impl Periods {
    pub fn new(mode: Mode, dial_hz: u64) -> Self {
        Periods { mode, dial_hz, start_ms: 0, last_ms: 0, audio: Vec::new(), next_stage: 0, skip: true }
    }

    /// Follow a change of mode or frequency. The current period is dropped,
    /// because its audio would be a mix of both.
    pub fn set(&mut self, mode: Mode, dial_hz: u64) {
        if (mode, dial_hz) != (self.mode, self.dial_hz) {
            (self.mode, self.dial_hz, self.skip) = (mode, dial_hz, true);
            self.start_ms = self.last_ms / self.length() * self.length();
        }
    }

    /// Ignore the rest of this period, because we are transmitting in it.
    pub fn skip(&mut self) {
        self.skip = true;
    }

    fn length(&self) -> u64 {
        u64::from(self.mode.period_ms())
    }

    /// Add 12 kHz audio with the time it arrived. Returns a job when there is
    /// enough audio for the next decoder pass.
    pub fn push(&mut self, arrived_ms: u64, samples: &[f32]) -> Option<Job> {
        let start = arrived_ms / self.length() * self.length();
        let gap = arrived_ms.abs_diff(self.last_ms) > 1000;
        self.last_ms = arrived_ms;
        if start != self.start_ms {
            self.start_ms = start;
            self.audio.clear();
            self.next_stage = 0;
            // The decoder needs the period from its beginning.
            self.skip = arrived_ms - start > 500;
        } else if gap {
            self.skip = true;
        }
        if self.skip {
            return None;
        }
        self.audio.extend(samples.iter().map(|s| (s * 32767.0).clamp(-32768.0, 32767.0) as i16));
        let stage = *self.mode.decode_stages().get(self.next_stage)?;
        let audio = self.audio.get(..stage as usize * STAGE_SAMPLES)?.to_vec();
        self.next_stage += 1;
        Some(Job { mode: self.mode, dial_hz: self.dial_hz, start_ms: self.start_ms, stage, audio })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed audio in 10 ms pieces and list the jobs as (period start, stage).
    fn feed(p: &mut Periods, from_ms: u64, to_ms: u64) -> Vec<(u64, u32)> {
        (from_ms..to_ms)
            .step_by(10)
            .filter_map(|t| p.push(t, &[0.0; 120]))
            .inspect(|j| assert_eq!(j.audio.len(), j.stage as usize * STAGE_SAMPLES))
            .map(|j| (j.start_ms, j.stage))
            .collect()
    }

    #[test]
    fn makes_every_pass_and_skips_a_partial_period() {
        let mut p = Periods::new(Mode::Ft8, 1);
        assert_eq!(
            feed(&mut p, 4_000, 45_000),
            [(15_000, 41), (15_000, 47), (15_000, 50), (30_000, 41), (30_000, 47), (30_000, 50)]
        );
        let mut p = Periods::new(Mode::Ft4, 1);
        assert_eq!(feed(&mut p, 1_000, 22_500), [(7_500, 21), (15_000, 21)]);
    }

    #[test]
    fn drops_mixed_and_broken_periods() {
        let mut p = Periods::new(Mode::Ft8, 1);
        assert!(feed(&mut p, 14_000, 20_000).is_empty());
        p.set(Mode::Ft8, 2);
        assert!(feed(&mut p, 20_000, 30_000).is_empty());
        assert_eq!(feed(&mut p, 30_000, 42_500), [(30_000, 41)]);
        // Nothing arrived for three seconds.
        assert!(feed(&mut p, 45_000, 50_000).is_empty());
        assert!(feed(&mut p, 53_000, 60_000).is_empty());
        assert_eq!(feed(&mut p, 60_000, 72_500), [(60_000, 41)]);
        // Changing mode mid-period waits for that mode's next period.
        p.set(Mode::Ft4, 2);
        assert_eq!(feed(&mut p, 72_500, 82_490), [(75_000, 21)]);
    }
}
