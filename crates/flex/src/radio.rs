use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use crate::AUDIO_PORT;
use crate::guard::Guard;
use socket2::{Domain, Protocol, Socket, Type};

const COMMAND_PORT: u16 = 4992;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Split "a=1 b=2" into a map. Words without "=" are skipped.
pub fn parse_fields(text: &str) -> HashMap<String, String> {
    text.split_whitespace()
        .filter_map(|w| w.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Wait for the once-a-second announcement each radio broadcasts.
pub fn discover(wait: Duration) -> io::Result<Option<(IpAddr, HashMap<String, String>)>> {
    // Share the port, because SmartSDR and similar programs listen on it too.
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], COMMAND_PORT)).into())?;
    let socket = UdpSocket::from(socket);
    let end = Instant::now() + wait;
    let mut buf = [0u8; 2048];
    while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
        socket.set_read_timeout(Some(left))?;
        match socket.recv_from(&mut buf) {
            Ok((n, from)) if n > 28 => {
                let text = String::from_utf8_lossy(&buf[28..n]);
                let fields = parse_fields(text.trim_end_matches('\0'));
                if fields.contains_key("model") {
                    return Ok(Some((from.ip(), fields)));
                }
            }
            Ok(_) => {}
            Err(e) if is_timeout(&e) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

/// What we know about one receiver.
#[derive(Clone, Debug, Default)]
pub struct Slice(pub HashMap<String, String>);

impl Slice {
    /// Dial frequency.
    pub fn freq_hz(&self) -> u64 {
        self.get("RF_frequency").parse::<f64>().map_or(0, |m| (m * 1e6).round() as u64)
    }

    pub fn get(&self, key: &str) -> &str {
        self.0.get(key).map_or("", String::as_str)
    }
    pub fn is_on(&self, key: &str) -> bool {
        self.get(key) == "1"
    }
}

/// Carries audio packets. The radio receives them on port 4991 but sends from
/// port 4993, so packets are accepted from any port on the radio's address.
pub struct AudioSocket {
    udp: UdpSocket,
    radio: SocketAddr,
}

impl AudioSocket {
    /// Wait for the next packet, or fail with a timeout error.
    pub fn receive(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let end = Instant::now() + timeout;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "no audio from the radio"));
            }
            self.udp.set_read_timeout(Some(left))?;
            match self.udp.recv_from(buf) {
                Ok((n, from)) if from.ip() == self.radio.ip() => return Ok(n),
                Ok(_) => {}
                Err(e) if is_timeout(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }

    pub fn send(&self, packet: &[u8]) -> io::Result<()> {
        self.udp.send_to(packet, self.radio).map(drop)
    }
}

/// A connection to one radio. Streams it creates end when it is dropped.
pub struct Radio {
    tcp: TcpStream,
    audio: AudioSocket,
    pending: Vec<u8>,
    sequence: u32,
    /// We asked the radio to transmit and have not confirmed that it stopped.
    keyed: bool,
    guard: Option<Guard>,
    address: SocketAddr,
    pub state: State,
}

impl Drop for Radio {
    /// Last resort: never leave the radio transmitting.
    fn drop(&mut self) {
        if self.keyed {
            let _ = self.tcp.write_all(b"C999999|xmit 0\n");
        }
    }
}

/// What the radio has told us about itself.
#[derive(Debug, Default)]
pub struct State {
    pub handle: String,
    pub slices: BTreeMap<u32, Slice>,
    /// Current transmit settings. Each program with a screen has its own, so
    /// these are only right after [`Radio::join`].
    pub transmit: HashMap<String, String>,
    /// Saved transmit settings for each band, by band name such as "20".
    pub band_transmit: HashMap<String, HashMap<String, String>>,
    pub interlock: HashMap<String, String>,
    /// Audio streams of every connected program, by stream ID.
    pub streams: HashMap<u32, HashMap<String, String>>,
    /// Client IDs of programs with a screen, such as SmartSDR, by handle.
    pub gui_clients: HashMap<String, String>,
}

impl Radio {
    /// Connect to the radio at the address in FLEX_IP, or to the first one found.
    pub fn find() -> io::Result<Radio> {
        if let Ok(ip) = std::env::var("FLEX_IP") {
            let ip = ip.parse().map_err(|_| io::Error::other("FLEX_IP is not an IP address"))?;
            return Radio::connect(ip);
        }
        match discover(Duration::from_secs(5))? {
            Some((ip, _)) => Radio::connect(ip),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no radio found. On a Mac, allow WSJTWorkstation (or Terminal, if you started it there) in \
                 System Settings > Privacy & Security > Local Network. If it is allowed, enter the \
                 radio's address in Settings",
            )),
        }
    }

    pub fn ip(&self) -> IpAddr {
        self.audio.radio.ip()
    }

    pub fn connect(ip: IpAddr) -> io::Result<Radio> {
        Radio::connect_to(SocketAddr::new(ip, COMMAND_PORT), AUDIO_PORT)
    }

    /// Connect to a command address and audio port, for simulated radios.
    pub fn connect_to(address: SocketAddr, audio_port: u16) -> io::Result<Radio> {
        let ip = address.ip();
        let tcp = TcpStream::connect_timeout(&address, REPLY_TIMEOUT)?;
        tcp.set_nodelay(true)?;
        let udp = UdpSocket::bind(("0.0.0.0", 0))?;
        let mut radio = Radio {
            tcp,
            audio: AudioSocket { udp, radio: SocketAddr::new(ip, audio_port) },
            pending: Vec::new(),
            sequence: 0,
            keyed: false,
            guard: None,
            address,
            state: State::default(),
        };
        let end = Instant::now() + REPLY_TIMEOUT;
        while radio.state.handle.is_empty() {
            if Instant::now() > end {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "radio did not greet us"));
            }
            radio.poll(Duration::from_millis(100))?;
        }
        let port = radio.audio.udp.local_addr()?.port();
        radio.command(&format!("client udpport {port}"))?;
        for topic in ["client", "slice", "tx", "dax"] {
            radio.command(&format!("sub {topic} all"))?;
        }
        // The current state follows the replies.
        radio.poll_for(Duration::from_millis(500))?;
        Ok(radio)
    }

    /// Send a command and wait for its reply text.
    pub fn command(&mut self, text: &str) -> io::Result<String> {
        self.sequence += 1;
        let prefix = format!("R{}|", self.sequence);
        self.tcp.write_all(format!("C{}|{text}\n", self.sequence).as_bytes())?;
        let end = Instant::now() + REPLY_TIMEOUT;
        while Instant::now() < end {
            for line in self.poll(Duration::from_millis(50))? {
                let Some(reply) = line.strip_prefix(&prefix) else { continue };
                let (code, message) = reply.split_once('|').unwrap_or((reply, ""));
                if u32::from_str_radix(code, 16) == Ok(0) {
                    return Ok(message.to_string());
                }
                return Err(io::Error::other(format!("radio refused \"{text}\": {code} {message}")));
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, format!("no reply to \"{text}\"")))
    }

    /// Keep reading status updates for a while.
    pub fn poll_for(&mut self, time: Duration) -> io::Result<()> {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.poll(Duration::from_millis(50))?;
        }
        Ok(())
    }

    /// Read whatever has arrived, update our state, and return the lines.
    /// While transmitting, call this at least every second.
    pub fn poll(&mut self, wait: Duration) -> io::Result<Vec<String>> {
        if self.keyed
            && let Some(g) = &mut self.guard
        {
            g.beat()?;
        }
        self.tcp.set_read_timeout(Some(wait))?;
        let mut buf = [0u8; 16_384];
        match self.tcp.read(&mut buf) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "radio closed the connection")),
            Ok(n) => self.pending.extend(&buf[..n]),
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(e),
        }
        let mut lines = Vec::new();
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&raw).trim().to_string();
            self.state.update(&line);
            lines.push(line);
        }
        Ok(lines)
    }

    /// Join the session of a program with a screen, so that transmit settings and
    /// actions are that program's. This changes no settings.
    pub fn join(&mut self, client_handle: &str) -> io::Result<()> {
        let id = self.state.gui_clients.get(client_handle).cloned();
        let id = id.ok_or_else(|| io::Error::other("that program is no longer connected"))?;
        self.state.transmit.clear(); // values from before joining are not ours
        self.command(&format!("client bind client_id={id}"))?;
        self.poll_for(Duration::from_millis(500))
    }

    /// Run the radio ourselves, for when no other program is open: register as a
    /// program with a screen and make sure we have a slice with DAX audio.
    /// `client_id` is what an earlier call returned, or empty the first time; the
    /// radio uses it to remember our settings.
    pub fn start_own_session(&mut self, client_id: &str, freq_hz: u64) -> io::Result<String> {
        let reply = self.command(format!("client gui {client_id}").trim())?;
        // Only a label for other programs to show, and some firmware refuses
        // names it does not know.
        if let Err(e) = self.command("client program WSJTWorkstation")
            && e.kind() != io::ErrorKind::Other
        {
            return Err(e);
        }
        self.poll_for(Duration::from_millis(1000))?; // the radio may restore our slices
        let handle = u32::from_str_radix(self.state.handle.trim_start_matches("0x"), 16).ok();
        let ours = |s: &Slice| {
            handle.is_some() && u32::from_str_radix(s.get("client_handle").trim_start_matches("0x"), 16).ok() == handle
        };
        let found = self.state.slices.iter().find(|(_, s)| ours(s)).map(|(n, _)| *n);
        let slice = match found {
            Some(n) => n,
            None => self
                .command(&format!("slice create freq={} ant=ANT1 mode=DIGU", mhz(freq_hz)))?
                .trim()
                .parse()
                .map_err(|_| io::Error::other("the radio did not say which slice it made"))?,
        };
        // The radio starts a new program on a default frequency in USB. Later it
        // brings back our last one, which we keep.
        let last = self.state.slices.get(&slice).map_or(0, Slice::freq_hz);
        self.tune(slice, if client_id.is_empty() || last == 0 { freq_hz } else { last })?;
        self.set_slice(slice, "dax", "1")?;
        self.command(&format!("filt {slice} 0 4000"))?;
        self.poll_for(Duration::from_millis(500))?;
        Ok(if reply.trim().is_empty() { client_id.to_string() } else { reply.trim().to_string() })
    }

    /// Move a slice to a dial frequency and switch it to DIGU.
    pub fn tune(&mut self, slice: u32, freq_hz: u64) -> io::Result<()> {
        self.command(&format!("slice tune {slice} {}", mhz(freq_hz)))?;
        self.state.note_slice(slice, "RF_frequency", &mhz(freq_hz));
        if self.state.slices.get(&slice).is_some_and(|s| s.get("mode") != "DIGU") {
            self.set_slice(slice, "mode", "DIGU")?;
        }
        Ok(())
    }

    fn set_slice(&mut self, slice: u32, key: &str, value: &str) -> io::Result<()> {
        self.command(&format!("slice set {slice} {key}={value}"))?;
        self.state.note_slice(slice, key, value);
        Ok(())
    }

    /// Start receiving DAX audio. Returns the stream ID.
    pub fn start_receive_audio(&mut self, dax_channel: u32) -> io::Result<u32> {
        let id = self.command(&format!("stream create type=dax_rx dax_channel={dax_channel}"))?;
        parse_stream(&id)
    }

    /// Prepare to send transmit audio. This does not key the radio.
    pub fn start_transmit_audio(&mut self) -> io::Result<u32> {
        let id = parse_stream(&self.command("stream create type=dax_tx")?)?;
        // Several programs can have a transmit stream. The radio only transmits
        // audio from the selected one, and a new stream starts unselected.
        self.command(&format!("stream set 0x{id:08X} tx=1"))?;
        self.poll_for(Duration::from_millis(300))?;
        if !self.transmit_audio_selected(id) {
            return Err(io::Error::other("the radio did not select our transmit audio"));
        }
        Ok(id)
    }

    /// Is this the stream the radio transmits? Another program can take over.
    pub fn transmit_audio_selected(&self, id: u32) -> bool {
        self.state.streams.get(&id).and_then(|s| s.get("tx")).is_some_and(|v| v == "1")
    }

    /// End a stream we started.
    pub fn end_stream(&mut self, id: u32) -> io::Result<()> {
        self.state.streams.remove(&id);
        self.command(&format!("stream remove 0x{id:08X}")).map(drop)
    }

    /// Change a transmit setting, such as "rfpower".
    pub fn set_transmit_option(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.command(&format!("transmit set {key}={value}"))?;
        // The radio does not report our own changes back to us.
        self.state.transmit.insert(key.into(), value.into());
        Ok(())
    }

    /// Start receiving meter readings, and return the transmitter's meters by
    /// number with their names, such as "FWDPWR".
    pub fn start_transmit_meters(&mut self) -> io::Result<HashMap<u16, String>> {
        let names = parse_transmit_meters(&self.command("meter list")?);
        self.command("sub meter all")?;
        Ok(names)
    }

    /// Key or unkey the transmitter.
    pub fn set_transmit(&mut self, on: bool) -> io::Result<()> {
        if on {
            let guard = self.guard.as_mut().ok_or_else(|| io::Error::other("no transmit guard is running"))?;
            guard.arm()?;
            self.keyed = true; // even if the reply gets lost
            return self.command("xmit 1").map(drop);
        }
        self.command("xmit 0")?;
        self.keyed = false;
        if let Some(g) = &mut self.guard {
            g.disarm();
        }
        Ok(())
    }

    /// Set the guard that unkeys the radio if this program fails. Without one,
    /// transmitting is refused.
    pub fn set_guard(&mut self, guard: Guard) {
        self.guard = Some(guard);
    }

    pub fn has_guard(&mut self) -> bool {
        self.guard.as_mut().is_some_and(Guard::is_running)
    }

    /// The radio's command address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn keyed(&self) -> bool {
        self.keyed
    }

    /// Socket for audio packets to and from the radio.
    pub fn audio_socket(&self) -> io::Result<AudioSocket> {
        Ok(AudioSocket { udp: self.audio.udp.try_clone()?, radio: self.audio.radio })
    }
}

impl State {
    /// Record a change we made. The radio reports changes to every program
    /// except the one that asked for them.
    fn note_slice(&mut self, slice: u32, key: &str, value: &str) {
        if let Some(s) = self.slices.get_mut(&slice) {
            s.0.insert(key.to_string(), value.to_string());
        }
    }

    fn update(&mut self, line: &str) {
        if let Some(h) = line.strip_prefix('H') {
            self.handle = h.to_string();
        }
        let Some((_, status)) = line.strip_prefix('S').and_then(|l| l.split_once('|')) else { return };
        let (topic, rest) = status.split_once(' ').unwrap_or((status, ""));
        let fields = parse_fields(rest);
        let id = rest.split_whitespace().next().unwrap_or("");
        match topic {
            "slice" => {
                let Ok(n) = id.parse() else { return };
                if fields.get("in_use").is_some_and(|v| v == "0") {
                    self.slices.remove(&n);
                } else {
                    self.slices.entry(n).or_default().0.extend(fields);
                }
            }
            "transmit" if id == "band" => {
                if let Some(band) = fields.get("band_name").cloned() {
                    self.band_transmit.entry(band).or_default().extend(fields);
                }
            }
            "transmit" => self.transmit.extend(fields),
            "stream" => {
                let Ok(n) = parse_stream(id) else { return };
                if rest.contains(" removed") {
                    self.streams.remove(&n);
                } else {
                    self.streams.entry(n).or_default().extend(fields);
                }
            }
            "interlock" => self.interlock.extend(fields),
            "client" => {
                if rest.contains(" disconnected") {
                    self.gui_clients.remove(id);
                } else if let Some(c) = fields.get("client_id").filter(|c| !c.is_empty()) {
                    self.gui_clients.insert(id.to_string(), c.clone());
                }
            }
            _ => {}
        }
    }
}

/// Frequency text for the radio's commands.
fn mhz(freq_hz: u64) -> String {
    format!("{}.{:06}", freq_hz / 1_000_000, freq_hz % 1_000_000)
}

/// Read a list like "7.src=TX-#7.num=1#7.nam=FWDPWR#", keeping transmitter meters.
fn parse_transmit_meters(list: &str) -> HashMap<u16, String> {
    let mut names = HashMap::new();
    let mut transmit = Vec::new();
    for item in list.split('#') {
        let Some((key, value)) = item.split_once('=') else { continue };
        let Some((Ok(n), key)) = key.trim().split_once('.').map(|(n, k)| (n.parse::<u16>(), k)) else { continue };
        match key {
            "src" if value.starts_with("TX") => transmit.push(n),
            "nam" => drop(names.insert(n, value.to_string())),
            _ => {}
        }
    }
    names.retain(|n, _| transmit.contains(n));
    names
}

fn parse_stream(reply: &str) -> io::Result<u32> {
    u32::from_str_radix(reply.trim().trim_start_matches("0x"), 16)
        .map_err(|_| io::Error::other(format!("unexpected stream ID \"{reply}\"")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn band_settings_do_not_replace_current_power() {
        let mut s = State::default();
        s.update("S1|transmit freq=14.077500 rfpower=0 tunepower=15");
        s.update("S1|transmit band 9 band_name=20 rfpower=0 tunepower=15");
        s.update("S1|transmit band 3 band_name=160 rfpower=100 tunepower=15");
        assert_eq!(s.transmit["rfpower"], "0");
        assert_eq!(s.band_transmit["160"]["rfpower"], "100");
        s.update("S1|transmit rfpower=5");
        assert_eq!(s.transmit["rfpower"], "5");
    }

    #[test]
    fn tracks_the_selected_transmit_stream() {
        let mut s = State::default();
        s.update("S1|stream 0x84000002 type=dax_tx client_handle=0x1 tx=0 ip=10.0.0.2");
        s.update("S1|stream 0x84000002 type=dax_tx client_handle=0x1 tx=1 ip=10.0.0.2");
        assert_eq!(s.streams[&0x8400_0002]["tx"], "1");
        s.update("S1|stream 0x84000002 removed");
        assert!(s.streams.is_empty());
    }

    #[test]
    fn lists_only_transmitter_meters() {
        let m = parse_transmit_meters("7.src=TX-#7.num=1#7.nam=FWDPWR#12.src=AMP#12.nam=FWD#");
        assert_eq!(m, HashMap::from([(7, "FWDPWR".to_string())]));
    }

    #[test]
    fn remembers_our_own_changes() {
        let mut s = State::default();
        s.update("S1|slice 0 in_use=1 RF_frequency=14.100000 mode=USB");
        s.note_slice(0, "RF_frequency", &mhz(7_047_500));
        assert_eq!(s.slices[&0].freq_hz(), 7_047_500);
        s.update("S1|slice 0 RF_frequency RF_frequency=14.076000");
        assert_eq!(s.slices[&0].freq_hz(), 14_076_000);
        s.note_slice(3, "mode", "DIGU"); // closed meanwhile
        assert!(!s.slices.contains_key(&3));
    }

    #[test]
    fn slices_come_and_go() {
        let mut s = State::default();
        s.update("S1|slice 0 in_use=1 mode=CW tx=1");
        s.update("S1|slice 0 mode=DIGU");
        assert!(s.slices[&0].get("mode") == "DIGU" && s.slices[&0].is_on("tx"));
        s.update("S1|slice 0 in_use=0");
        assert!(s.slices.is_empty());
    }
}
