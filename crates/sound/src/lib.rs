//! Sound devices: list them, and receive from or play to one by name.
//! Only macOS for now.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as system;

#[cfg(not(target_os = "macos"))]
mod system {
    use super::*;
    pub struct Stream;
    pub fn devices(_: Direction) -> Vec<String> {
        Vec::new()
    }
    pub fn open(_: &str, _: Direction, _: Arc<Ring>) -> io::Result<(Stream, u32)> {
        Err(io::Error::other("sound devices work only on a Mac so far"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Direction {
    /// From the device to us.
    In,
    Out,
}

/// Names of the devices that can be used in this direction.
pub fn devices(direction: Direction) -> Vec<String> {
    system::devices(direction)
}

/// Seconds of sound that fit in a [`Ring`] at 48 kHz.
const RING_SECONDS: usize = 10;

/// Carries sound between us and the system's sound thread, which must never
/// wait. One side writes, and one reads.
pub struct Ring {
    samples: Box<[AtomicU32]>,
    written: AtomicU64,
    read: AtomicU64,
    /// Drop what is waiting, at the next read.
    discard: AtomicBool,
}

impl Default for Ring {
    fn default() -> Ring {
        let samples = (0..RING_SECONDS * 48_000).map(|_| AtomicU32::new(0)).collect();
        Ring { samples, written: AtomicU64::new(0), read: AtomicU64::new(0), discard: AtomicBool::new(false) }
    }
}

impl Ring {
    /// Add sound while there is room. Returns how many samples were added.
    pub fn write(&self, samples: impl Iterator<Item = f32>) -> usize {
        let start = self.written.load(Relaxed);
        let room = self.samples.len() - (start - self.read.load(Acquire)) as usize;
        let mut n = 0;
        for s in samples.take(room) {
            self.samples[(start as usize + n) % self.samples.len()].store(s.to_bits(), Relaxed);
            n += 1;
        }
        self.written.store(start + n as u64, Release);
        n
    }

    /// Take the next sample, if there is one.
    pub fn take(&self) -> Option<f32> {
        if self.discard.swap(false, AcqRel) {
            self.read.store(self.written.load(Acquire), Release);
        }
        let at = self.read.load(Relaxed);
        if at == self.written.load(Acquire) {
            return None;
        }
        let s = f32::from_bits(self.samples[at as usize % self.samples.len()].load(Relaxed));
        self.read.store(at + 1, Release);
        Some(s)
    }

    pub fn len(&self) -> usize {
        (self.written.load(Acquire) - self.read.load(Acquire)) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Sound arriving from a device, its first channel.
pub struct Input {
    ring: Arc<Ring>,
    pub rate: u32,
    _stream: Option<system::Stream>,
}

impl Input {
    pub fn open(name: &str) -> io::Result<Input> {
        let ring = Arc::new(Ring::default());
        let (stream, rate) = system::open(name, Direction::In, ring.clone())?;
        Ok(Input { ring, rate, _stream: Some(stream) })
    }

    /// Takes its sound from `ring` instead of a device, for tests.
    pub fn simulated(ring: Arc<Ring>, rate: u32) -> Input {
        Input { ring, rate, _stream: None }
    }

    /// Everything that arrived since the last call.
    pub fn read(&mut self) -> Vec<f32> {
        (0..self.ring.len()).map_while(|_| self.ring.take()).collect()
    }
}

/// A device to play sound on, in all its channels. Silent when given nothing.
pub struct Output {
    ring: Arc<Ring>,
    pub rate: u32,
    _stream: Option<system::Stream>,
}

impl Output {
    pub fn open(name: &str) -> io::Result<Output> {
        let ring = Arc::new(Ring::default());
        let (stream, rate) = system::open(name, Direction::Out, ring.clone())?;
        Ok(Output { ring, rate, _stream: Some(stream) })
    }

    /// Gives its sound to `ring` instead of a device, for tests.
    pub fn simulated(ring: Arc<Ring>, rate: u32) -> Output {
        Output { ring, rate, _stream: None }
    }

    /// Add sound to play. Returns how many samples there was room for.
    pub fn play(&mut self, samples: &[f32]) -> usize {
        self.ring.write(samples.iter().copied())
    }

    /// Be silent, without playing the rest.
    pub fn stop(&mut self) {
        self.ring.discard.store(true, Release);
    }

    /// Samples still to be played.
    pub fn waiting(&self) -> usize {
        self.ring.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_order_and_never_overflows() {
        let ring = Arc::new(Ring::default());
        let size = RING_SECONDS * 48_000;
        assert_eq!(ring.write((0..size + 5).map(|i| i as f32)), size);
        assert_eq!((ring.len(), ring.take()), (size, Some(0.0)));
        while ring.take().is_some() {}
        assert!(ring.is_empty());
        let mut out = Output::simulated(ring.clone(), 48_000);
        assert_eq!((out.play(&[1.0; 9]), out.waiting()), (9, 9));
        out.stop();
        assert_eq!((ring.take(), out.waiting()), (None, 0));
        // From one thread to another, more than fits at once.
        let total = 3 * size;
        let writer = ring.clone();
        let t = std::thread::spawn(move || {
            let mut sent = 0;
            while sent < total {
                sent += writer.write((sent..(sent + 512).min(total)).map(|i| i as f32));
            }
        });
        let mut next = 0;
        while next < total {
            if let Some(s) = ring.take() {
                assert_eq!(s, next as f32);
                next += 1;
            }
        }
        t.join().unwrap();
    }

    #[test]
    fn says_which_device_is_missing() {
        let why = Input::open("No Such Device").err().unwrap().to_string();
        assert!(cfg!(not(target_os = "macos")) || why.contains("No Such Device"), "{why}");
    }
}
