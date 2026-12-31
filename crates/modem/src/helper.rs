use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::Mode;

/// A running `ws-decoder` process.
///
/// Keep one running for decoding, because it remembers earlier callsigns and
/// decodes. Use a second one for encoding so transmitting never waits for a
/// decode. Calls block. After an I/O error, drop it and start a new one.
pub struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

/// Settings for one decoder pass.
#[derive(Clone, Debug)]
pub struct DecodeRequest {
    pub mode: Mode,
    /// Start of the period as hhmmss.
    pub utc: u32,
    /// Which pass this is; see [`Mode::decode_stages`].
    pub stage: u32,
    pub rx_hz: u32,
    pub tx_hz: u32,
    pub low_hz: u32,
    pub high_hz: u32,
    /// 1 (fast) to 3 (deep).
    pub depth: u8,
    /// Progress of the current QSO, 0 to 5, as WSJT-X counts it.
    pub progress: u8,
    pub my_call: String,
    pub my_grid: String,
    pub his_call: String,
    pub his_grid: String,
    /// How far from the receive frequency to use QSO knowledge, in Hz.
    pub ap_width_hz: u32,
    /// True when decoding a recording instead of live audio.
    pub from_file: bool,
}

impl DecodeRequest {
    pub fn new(mode: Mode, utc: u32, stage: u32) -> Self {
        DecodeRequest {
            mode,
            utc,
            stage,
            rx_hz: 1500,
            tx_hz: 1500,
            low_hz: 200,
            high_hz: 4000,
            depth: 3,
            progress: 0,
            my_call: String::new(),
            my_grid: String::new(),
            his_call: String::new(),
            his_grid: String::new(),
            ap_width_hz: 50,
            from_file: false,
        }
    }
}

/// One decoded message.
#[derive(Clone, Debug, PartialEq)]
pub struct Decode {
    pub utc: u32,
    pub snr_db: i32,
    pub dt_s: f32,
    pub freq_hz: u32,
    pub message: String,
    /// The decoder marked this as possibly wrong.
    pub low_confidence: bool,
    /// Decoded with help from known QSO information, such as "a1".
    pub ap: Option<String>,
}

impl Decode {
    /// Parse a line in the fixed columns printed by the WSJT-X decoder.
    pub fn parse(line: &str) -> Option<Decode> {
        let col = |a: usize, b: usize| line.get(a..b.min(line.len())).unwrap_or("").trim();
        let mut message = col(24, 60).to_string();
        let mut low_confidence = col(60, 61) == "?";
        if let Some(m) = message.strip_suffix(" ?") {
            message = m.trim_end().to_string();
            low_confidence = true;
        }
        if message.is_empty() {
            return None;
        }
        let ap = col(62, 64);
        Some(Decode {
            utc: col(0, 6).parse().ok()?,
            snr_db: col(6, 10).parse().ok()?,
            dt_s: col(10, 15).parse().ok()?,
            freq_hz: col(15, 20).parse().ok()?,
            message,
            low_confidence,
            ap: (!ap.is_empty()).then(|| ap.to_string()),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Encoded {
    pub tones: Vec<u8>,
    /// The message as others will decode it. This differs from the request when
    /// free text is cut to 13 characters, so check it before transmitting.
    pub sent: String,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

impl Helper {
    /// Start the helper. It writes scratch files to `work_dir`, so give each
    /// helper its own.
    pub fn start(program: &Path, work_dir: &Path) -> io::Result<Helper> {
        let mut child = Command::new(program)
            .arg(".")
            .current_dir(work_dir)
            .env("OMP_STACKSIZE", "10M")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut helper = Helper { child, stdin, stdout };
        let hello = helper.read_line()?;
        if hello != "READY 1" {
            return Err(io::Error::other(format!("unexpected helper greeting: {hello}")));
        }
        Ok(helper)
    }

    pub fn decode(&mut self, req: &DecodeRequest, samples: &[i16]) -> io::Result<Vec<Decode>> {
        let lines = self.decode_lines(req, samples)?;
        Ok(lines.iter().filter_map(|l| Decode::parse(l)).collect())
    }

    /// Like [`Helper::decode`], but returns the decoder's own text.
    pub fn decode_lines(&mut self, req: &DecodeRequest, samples: &[i16]) -> io::Result<Vec<String>> {
        let mut cmd = format!(
            "DECODE mode={} utc={} stage={} rx={} tx={} low={} high={} depth={} progress={} apwidth={} disk={}",
            req.mode.name(), req.utc, req.stage, req.rx_hz, req.tx_hz, req.low_hz, req.high_hz,
            req.depth, req.progress, req.ap_width_hz, u8::from(req.from_file)
        );
        for (key, value) in [
            ("mycall", &req.my_call),
            ("mygrid", &req.my_grid),
            ("hiscall", &req.his_call),
            ("hisgrid", &req.his_grid),
        ] {
            if value.is_empty() {
                continue;
            }
            if !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'/') {
                return Err(invalid(format!("{key} has invalid characters")));
            }
            cmd += &format!(" {key}={value}");
        }
        cmd += &format!(" samples={}", samples.len());
        let audio: Vec<u8> = samples.iter().flat_map(|s| s.to_ne_bytes()).collect();
        self.request(&cmd, &audio)
    }

    pub fn encode(&mut self, mode: Mode, message: &str) -> io::Result<Encoded> {
        if !message.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(invalid("message has invalid characters"));
        }
        let lines = self.request(&format!("ENCODE {} {message}", mode.name()), &[])?;
        let field = |name: &str| lines.iter().find_map(|l| l.strip_prefix(name));
        let tones = field("TONES ")
            .and_then(|t| t.split(' ').map(|v| v.parse().ok()).collect::<Option<Vec<u8>>>())
            .ok_or_else(|| io::Error::other("helper sent no tones"))?;
        let sent = field("SENT ").unwrap_or("").to_string();
        Ok(Encoded { tones, sent })
    }

    fn request(&mut self, command: &str, data: &[u8]) -> io::Result<Vec<String>> {
        let stdin = self.stdin.as_mut().expect("open until dropped");
        writeln!(stdin, "{command}")?;
        stdin.write_all(data)?;
        stdin.flush()?;
        let mut lines = Vec::new();
        loop {
            let line = self.read_line()?;
            if line == "DONE" {
                return Ok(lines);
            }
            if let Some(e) = line.strip_prefix("ERROR ") {
                return Err(invalid(e));
            }
            lines.push(line);
        }
    }

    fn read_line(&mut self) -> io::Result<String> {
        let mut buf = Vec::new();
        // The limit guards against a helper that never ends its line.
        (&mut self.stdout).take(4096).read_until(b'\n', &mut buf)?;
        if buf.pop() != Some(b'\n') {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "decoder helper stopped"));
        }
        Ok(String::from_utf8_lossy(&buf).trim_end().to_string())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_decoder_columns() {
        let line = format!("133430 -12 -0.1 1234 ~  {:<37} {:<2}", "CQ POTA K1ABC FN42", "");
        let d = Decode::parse(&line).unwrap();
        assert_eq!((d.utc, d.snr_db, d.dt_s, d.freq_hz), (133430, -12, -0.1, 1234));
        assert_eq!(d.message, "CQ POTA K1ABC FN42");
        assert!(!d.low_confidence && d.ap.is_none());

        let line = format!("000015   3  0.2  500 +  {:<36}? a2", "W9XYZ K1ABC -11");
        let d = Decode::parse(&line).unwrap();
        assert_eq!(d.message, "W9XYZ K1ABC -11");
        assert!(d.low_confidence);
        assert_eq!(d.ap.as_deref(), Some("a2"));

        assert!(Decode::parse("").is_none());
        assert!(Decode::parse("<DecodeFinished>   0   5        0").is_none());
    }
}
