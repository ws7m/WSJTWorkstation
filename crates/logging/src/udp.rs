use std::io;
use std::net::{SocketAddr, UdpSocket};

use crate::{Qso, Utc};

/// The port WSJT-X and MacLoggerDX use by default.
pub const PORT: u16 = 2237;

const MAGIC: u32 = 0xADBC_CBDA;
const SCHEMA: u32 = 3;

/// Sends WSJT-X compatible messages to a computer, a multicast group, or a
/// network's broadcast address such as 192.168.1.255.
pub struct Broadcaster {
    socket: UdpSocket,
    target: SocketAddr,
    /// Name that receiving programs show for us.
    id: String,
}

/// Builds a message in the layout Qt's QDataStream uses.
struct Message(Vec<u8>);

impl Message {
    fn new(kind: u32, id: &str) -> Message {
        Message(Vec::new()).u32(MAGIC).u32(SCHEMA).u32(kind).text(id)
    }
    fn u32(mut self, v: u32) -> Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn u64(mut self, v: u64) -> Self {
        self.0.extend(v.to_be_bytes());
        self
    }
    fn text(self, v: &str) -> Self {
        let mut m = self.u32(v.len() as u32);
        m.0.extend(v.as_bytes());
        m
    }
    fn time(self, t: Utc) -> Self {
        let mut m = self.u64(t.julian_day() as u64).u32(t.ms_of_day());
        m.0.push(1); // UTC
        m
    }
}

impl Broadcaster {
    pub fn new(target: SocketAddr, id: &str) -> io::Result<Broadcaster> {
        let socket = UdpSocket::bind(("0.0.0.0", 0))?;
        socket.set_broadcast(true)?;
        Ok(Broadcaster { socket, target, id: id.to_string() })
    }

    /// Tell receivers we are running. Send at start and every 15 seconds.
    pub fn heartbeat(&self) -> io::Result<()> {
        self.send(Message::new(0, &self.id).u32(SCHEMA).text(env!("CARGO_PKG_VERSION")).text(""))
    }

    /// Announce a logged contact, as both a "QSO Logged" and a "Logged ADIF"
    /// message. A receiver should be set to use one of them.
    pub fn logged(&self, q: &Qso) -> io::Result<()> {
        let mut m = Message::new(5, &self.id).time(q.end).text(&q.call).text(&q.grid).u64(q.freq_hz);
        for v in [&q.mode, &q.report_sent, &q.report_received, &q.tx_power, &q.comment] {
            m = m.text(v);
        }
        // Name, then after the start time: operator, my call, my grid, contest
        // exchanges, propagation, satellite, satellite mode, receive frequency.
        m = m.text("").time(q.start).text("").text(&q.my_call).text(&q.my_grid);
        for _ in 0..6 {
            m = m.text("");
        }
        self.send(m)?;
        let adif = format!(
            "\n<adif_ver:5>3.1.0\n<programid:{}>{}\n<EOH>\n{}",
            self.id.len(), self.id, q.to_adif()
        );
        self.send(Message::new(12, &self.id).text(&adif))
    }

    /// Tell receivers we are closing.
    pub fn close(&self) -> io::Result<()> {
        self.send(Message::new(6, &self.id))
    }

    fn send(&self, m: Message) -> io::Result<()> {
        self.socket.send_to(&m.0, self.target).map(drop)
    }
}
