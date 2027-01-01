//! A simulated radio, for tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use super::{DONE, REFUSED, frame, take_frame};

pub struct State {
    frequency: Vec<u8>,
    mode: u8,
    data: u8,
    power: [u8; 2],
    pub transmitting: bool,
    /// Ever told to transmit.
    pub has_transmitted: bool,
    /// Knows neither data mode nor power.
    pub simple: bool,
    /// Says nothing when asked about data mode.
    pub silent: bool,
    pub refuses_to_transmit: bool,
    /// Answers nothing at all any more.
    pub dead: bool,
    /// Called with each start and end of transmitting.
    pub on_key: Option<Box<dyn Fn(bool) + Send>>,
}

impl State {
    /// Start or stop transmitting, as ordered or by itself.
    pub fn key(&mut self, on: bool) {
        self.has_transmitted |= on;
        if on != self.transmitting {
            self.transmitting = on;
            if let Some(f) = &self.on_key {
                f(on);
            }
        }
    }
}

pub struct Simulated {
    pub address: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl Simulated {
    /// Starts on 14.2 MHz LSB.
    pub fn start(civ: u8) -> Simulated {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let address = listener.local_addr().expect("just bound");
        let state = Arc::new(Mutex::new(State {
            frequency: super::frequency_bytes(14_200_000).to_vec(),
            mode: 0,
            data: 0,
            power: [0x01, 0x28],
            transmitting: false,
            has_transmitted: false,
            simple: false,
            silent: false,
            refuses_to_transmit: false,
            dead: false,
            on_key: None,
        }));
        let shared = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                thread::spawn(move || serve(stream, civ, &state));
            }
        });
        Simulated { address, state }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no panic while held")
    }

    /// The operator chooses USB with data mode.
    pub fn choose_data_mode(&self) {
        let mut s = self.state();
        (s.mode, s.data) = (1, 1);
    }

    /// The operator turns the dial.
    pub fn turn_dial(&self, hz: u64) {
        self.state().frequency = super::frequency_bytes(hz).to_vec();
    }

    pub fn frequency(&self) -> u64 {
        super::frequency_from(&self.state().frequency).expect("was checked")
    }
}

fn serve(mut stream: TcpStream, civ: u8, state: &Mutex<State>) {
    let (mut unread, mut buf) = (Vec::new(), [0u8; 256]);
    while let Ok(n @ 1..) = stream.read(&mut buf) {
        unread.extend_from_slice(&buf[..n]);
        while let Some(f) = take_frame(&mut unread) {
            // Many connections repeat what they are sent.
            let mut out = frame(f.to, f.from, &f.data);
            let (silent, dead) = {
                let s = state.lock().expect("no panic while held");
                (s.silent, s.dead)
            };
            if dead {
                continue;
            }
            if f.to == civ && !(f.data.starts_with(&[0x1A, 0x06]) && silent) {
                // Someone turns the dial just now, which is reported to all.
                out.extend(frame(0x00, civ, &[0x00, 0x00, 0x00, 0x20, 0x14, 0x00]));
                let answer = answer(&mut state.lock().expect("no panic while held"), &f.data, civ);
                out.extend(frame(f.from, civ, &answer));
            }
            // In two parts, as a network may deliver them.
            let (a, b) = out.split_at(out.len() / 2 + 1);
            if stream.write_all(a).and_then(|()| stream.write_all(b)).is_err() {
                return;
            }
        }
    }
}

fn answer(s: &mut State, data: &[u8], civ: u8) -> Vec<u8> {
    let with = |more: &[u8]| [data, more].concat();
    match data {
        [0x1A, 0x06, ..] | [0x14, 0x0A, ..] if s.simple => return vec![REFUSED],
        [0x03] => return with(&s.frequency),
        [0x04] => return with(&[s.mode, 0x01]),
        [0x1A, 0x06] => return with(&[s.data, 0x01]),
        [0x14, 0x0A] => return with(&s.power),
        [0x19, 0x00] => return with(&[civ]),
        [0x1C, 0x00] => return with(&[u8::from(s.transmitting)]),
        [0x05, f @ ..] if f.len() == 5 => s.frequency = f.to_vec(),
        [0x06, mode, _] => (s.mode, s.data) = (*mode, 0),
        [0x1A, 0x06, on, _] => s.data = *on,
        [0x14, 0x0A, high, low] => s.power = [*high, *low],
        [0x1C, 0x00, 1] if s.refuses_to_transmit => return vec![REFUSED],
        [0x1C, 0x00, on] => s.key(*on == 1),
        _ => return vec![REFUSED],
    }
    vec![DONE]
}
