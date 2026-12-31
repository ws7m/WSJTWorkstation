//! A separate small process that unkeys the radio if our program crashes,
//! freezes or is killed while transmitting. The radio does not do this itself.
//!
//! The program starts a copy of itself as the guard and talks to it through a
//! pipe, which the operating system closes however the program ends.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, thread};

use crate::Radio;

const FLAG: &str = "--transmit-guard";
/// Act if the program is silent for this long while transmitting.
const SILENCE: Duration = Duration::from_secs(3);
const BEAT_EVERY: Duration = Duration::from_millis(500);
/// Keep trying to unkey for this long.
const TRY_FOR: Duration = Duration::from_secs(120);

const KEYED: u8 = b'K';
const UNKEYED: u8 = b'U';

/// The program's end of the pipe.
pub struct Guard {
    child: Child,
    pipe: Option<ChildStdin>,
    last_beat: Instant,
}

impl Guard {
    /// Start a guard for the radio at this command address. The program must
    /// call [`run_if_guard`] first thing in `main`.
    pub fn start(radio: SocketAddr) -> io::Result<Guard> {
        let mut command = Command::new(env::current_exe()?);
        command.args([FLAG, &radio.to_string()]);
        Guard::start_with(command)
    }

    /// Start a guard with a command of the caller's choice, which must end up
    /// in [`run`].
    pub fn start_with(mut command: Command) -> io::Result<Guard> {
        // Its own process group, so Ctrl-C in a terminal does not end it too.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x200);
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let pipe = child.stdin.take();
        let out = child.stdout.take().expect("stdout is piped");
        let guard = Guard { child, pipe, last_beat: Instant::now() };
        // It says it is ready once it has reached the radio.
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // Read for as long as it runs: closing this end would make the
            // guard fail if it ever printed anything.
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if l.ends_with("GUARD READY") {
                    let _ = tx.send(true);
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(true) => Ok(guard),
            _ => Err(io::Error::other("the transmit guard could not reach the radio")),
        }
    }

    pub(crate) fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn tell(&mut self, state: u8) -> io::Result<()> {
        self.last_beat = Instant::now();
        let pipe = self.pipe.as_mut().expect("open until dropped");
        pipe.write_all(&[state]).map_err(|e| io::Error::other(format!("the transmit guard has stopped: {e}")))
    }

    /// Call before keying. If this fails, do not key.
    pub(crate) fn arm(&mut self) -> io::Result<()> {
        if !self.is_running() {
            return Err(io::Error::other("the transmit guard has stopped"));
        }
        self.tell(KEYED)
    }

    /// Call after the radio has confirmed that it is unkeyed.
    pub(crate) fn disarm(&mut self) {
        let _ = self.tell(UNKEYED); // if the guard is gone there is nothing to disarm
    }

    /// Call often while keyed.
    pub(crate) fn beat(&mut self) -> io::Result<()> {
        if self.last_beat.elapsed() >= BEAT_EVERY { self.tell(KEYED) } else { Ok(()) }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // Closing the pipe makes the guard unkey the radio, if it was armed,
        // and end by itself.
        self.pipe = None;
    }
}

/// If this process was started as a guard, be one, and never return.
pub fn run_if_guard() {
    let mut args = env::args().skip(1);
    if args.next().as_deref() == Some(FLAG) {
        let ok = args.next().and_then(|a| a.parse().ok()).is_some_and(|a| run(a).is_ok());
        std::process::exit(i32::from(!ok));
    }
}

/// The guard's work: wait until the program ends or falls silent, and unkey
/// the radio if it was transmitting.
pub fn run(radio: SocketAddr) -> io::Result<()> {
    drop(Radio::connect_to(radio, crate::AUDIO_PORT)?); // make sure we can
    println!("GUARD READY");
    io::stdout().flush()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for b in io::stdin().lock().bytes().map_while(Result::ok) {
            if tx.send(b).is_err() {
                return;
            }
        }
    });
    let mut armed = false;
    loop {
        // While not transmitting, silence is normal.
        let wait = if armed { SILENCE } else { Duration::from_secs(3600) };
        match rx.recv_timeout(wait) {
            Ok(b) => armed = b == KEYED,
            Err(RecvTimeoutError::Timeout) if armed => {
                unkey(radio)?;
                armed = false;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return if armed { unkey(radio) } else { Ok(()) },
        }
    }
}

/// Unkey and make sure of it.
fn unkey(address: SocketAddr) -> io::Result<()> {
    let end = Instant::now() + TRY_FOR;
    loop {
        let result = Radio::connect_to(address, crate::AUDIO_PORT).and_then(|mut radio| {
            radio.command("xmit 0")?;
            radio.poll_for(Duration::from_millis(300))?;
            Ok(radio.state.interlock.get("state").is_none_or(|s| s != "TRANSMITTING"))
        });
        match result {
            Ok(true) => return Ok(()),
            Err(e) if Instant::now() > end => return Err(e),
            Ok(false) if Instant::now() > end => return Err(io::Error::other("the radio is still transmitting")),
            _ => thread::sleep(Duration::from_millis(200)),
        }
    }
}
