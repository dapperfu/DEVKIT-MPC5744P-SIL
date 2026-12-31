//! The connection to an `e200-sim serve` named by `[sim] attach`: a Unix
//! socket where the host has them, or `tcp:HOST:PORT` everywhere.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer};

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Endpoint {
    Unix(PathBuf),
    /// HOST:PORT
    Tcp(String),
}

impl<'de> Deserialize<'de> for Endpoint {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(match s.strip_prefix("tcp:") {
            Some(addr) => Endpoint::Tcp(addr.to_string()),
            None => Endpoint::Unix(s.into()),
        })
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "{}", p.display()),
            Endpoint::Tcp(a) => write!(f, "tcp:{a}"),
        }
    }
}

impl Endpoint {
    /// Whether this host can open it, and for a Unix socket whether it is there.
    pub fn check(&self) -> Result<(), String> {
        match self {
            Endpoint::Unix(p) if cfg!(not(unix)) => Err(format!(
                "{}: Unix sockets are not supported on Windows; use tcp:HOST:PORT",
                p.display()
            )),
            Endpoint::Unix(p) if !p.exists() => Err(format!("no socket at {}", p.display())),
            _ => Ok(()),
        }
    }

    /// Connects, waiting up to 5 s for the server to come up, or until `quit`.
    pub fn connect(&self, quit: &dyn Fn() -> bool) -> Result<Stream, String> {
        let start = Instant::now();
        loop {
            match self.try_connect() {
                Ok(s) => return Ok(s),
                Err(e) if quit() || start.elapsed() >= Duration::from_secs(5) => return Err(format!("{self}: {e}")),
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn try_connect(&self) -> io::Result<Stream> {
        match self {
            #[cfg(unix)]
            Endpoint::Unix(p) => UnixStream::connect(p).map(Stream::Unix),
            #[cfg(not(unix))]
            Endpoint::Unix(_) => Err(io::ErrorKind::Unsupported.into()),
            Endpoint::Tcp(a) => connect_tcp(a, Duration::from_millis(500)).map(Stream::Tcp),
        }
    }
}

/// Connects within `timeout`. Windows otherwise takes 2 s to report that
/// nothing listens on a local port.
pub fn connect_tcp(addr: &str, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::from(io::ErrorKind::AddrNotAvailable);
    for a in addr.to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => {
                s.set_nodelay(true)?;
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub enum Stream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    pub fn try_clone(&self) -> io::Result<Stream> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.try_clone().map(Stream::Unix),
            Stream::Tcp(s) => s.try_clone().map(Stream::Tcp),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
            Stream::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
            Stream::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
            Stream::Tcp(s) => s.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_connects() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let e = Endpoint::Tcp(l.local_addr().unwrap().to_string());
        assert!(e.check().is_ok());
        assert_eq!(e.to_string(), format!("tcp:{}", l.local_addr().unwrap()));
        let mut s = e.connect(&|| false).unwrap();
        s.write_all(b"x").unwrap();
        let mut buf = [0u8];
        l.accept().unwrap().0.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"x");
    }
}
