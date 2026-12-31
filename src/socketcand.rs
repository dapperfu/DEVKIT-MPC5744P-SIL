//! A CAN port over the socketcand protocol in raw mode, which `vcan-gateway`
//! of vcan-rs speaks. Classical data frames only.

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use sim_kernel::SimTime;
use sim_mcu::control::CanFrame;
use sim_native::can::CanPort;

use crate::link::connect_tcp;

const TIMEOUT: Duration = Duration::from_millis(500);

pub struct Port {
    stream: TcpStream,
    /// Received and not yet parsed.
    buffer: Vec<u8>,
}

impl Port {
    pub fn open(server: &str, interface: &str) -> io::Result<Self> {
        let stream = connect_tcp(server, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut port = Self { stream, buffer: Vec::new() };
        port.expect("hi")?;
        write!(port.stream, "< open {interface} >")?;
        port.expect("ok")?;
        write!(port.stream, "< rawmode >")?;
        port.expect("ok")?;
        Ok(port)
    }

    fn expect(&mut self, wanted: &str) -> io::Result<()> {
        let start = Instant::now();
        loop {
            if let Some(m) = message(&mut self.buffer) {
                return if m == wanted { Ok(()) } else { Err(io::Error::other(format!("it says: {m}"))) };
            }
            if start.elapsed() > TIMEOUT {
                return Err(ErrorKind::TimedOut.into());
            }
            self.fill()?;
        }
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut chunk = [0; 4096];
        match self.stream.read(&mut chunk)? {
            0 => Err(ErrorKind::UnexpectedEof.into()),
            n => {
                self.buffer.extend(&chunk[..n]);
                Ok(())
            }
        }
    }
}

/// Takes the first complete `< ... >` out of the buffer.
fn message(buffer: &mut Vec<u8>) -> Option<String> {
    let end = buffer.iter().position(|b| *b == b'>')?;
    let text: Vec<u8> = buffer.drain(..=end).collect();
    let text = String::from_utf8_lossy(&text[..end]);
    Some(text.trim_start_matches(|c: char| c != '<').trim_start_matches('<').trim().to_string())
}

/// `frame 123 23.424242 11 22` (some servers leave out the spaces in the data).
fn parse(message: &str) -> Option<CanFrame> {
    let mut words = message.split_whitespace();
    if words.next()? != "frame" {
        return None;
    }
    let id = words.next()?;
    let _time = words.next()?;
    let hex: String = words.collect();
    if hex.len() % 2 != 0 || hex.len() > 16 || !hex.is_ascii() {
        return None;
    }
    let data = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(CanFrame {
        time: SimTime::ZERO,
        extended: id.len() > 3,
        id: u32::from_str_radix(id, 16).ok()?,
        remote: false,
        fd: false,
        brs: false,
        esi: false,
        data,
        source: String::new(),
    })
}

fn send_command(f: &CanFrame) -> String {
    let id = if f.extended { format!("{:08X}", f.id) } else { format!("{:03X}", f.id) };
    let data: String = f.data.iter().map(|b| format!("{b:02X} ")).collect();
    format!("< send {id} {} {data}>", f.data.len())
}

impl CanPort for Port {
    fn receive(&mut self) -> io::Result<Option<CanFrame>> {
        loop {
            while let Some(m) = message(&mut self.buffer) {
                if let Some(f) = parse(&m) {
                    return Ok(Some(f));
                }
            }
            self.stream.set_nonblocking(true)?;
            let filled = self.fill();
            self.stream.set_nonblocking(false)?;
            match filled {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    fn send(&mut self, frame: &CanFrame) -> io::Result<()> {
        if frame.fd || frame.remote {
            return Err(io::Error::new(ErrorKind::Unsupported, "only classical data frames pass to vcan-rs"));
        }
        self.stream.write_all(send_command(frame).as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_session() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let mut s = l.accept().unwrap().0;
            let hear = |s: &mut TcpStream, wanted: &str| {
                let mut b = vec![0; wanted.len()];
                s.read_exact(&mut b).unwrap();
                assert_eq!(String::from_utf8(b).unwrap(), wanted);
            };
            s.write_all(b"< hi >").unwrap();
            hear(&mut s, "< open vcan0 >");
            s.write_all(b"< ok >").unwrap();
            hear(&mut s, "< rawmode >");
            s.write_all(b"< ok >< frame 123 1.5 11 22 >< frame 00000012 1.6 AABB >").unwrap();
            hear(&mut s, "< send 7E1 2 FF 00 >");
        });
        let mut p = Port::open(&at, "vcan0").unwrap();
        let mut next = || loop {
            if let Some(f) = p.receive().unwrap() {
                break f;
            }
        };
        let f = next();
        assert_eq!((f.id, f.extended, f.data), (0x123, false, vec![0x11, 0x22]));
        let mut f = next();
        assert_eq!((f.id, f.extended, f.data.clone()), (0x12, true, vec![0xAA, 0xBB]));
        f.id = 0x7E1;
        f.extended = false;
        f.data = vec![0xFF, 0];
        p.send(&f).unwrap();
        server.join().unwrap();
    }
}
