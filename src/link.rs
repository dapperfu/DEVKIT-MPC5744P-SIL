//! The connections to QEMU: the SIL harness and QMP. Unix sockets where the
//! host has them, TCP on 127.0.0.1 on Windows. `tcp:HOST:PORT` names a TCP
//! one everywhere, as in scripts/e200_sil.py of the QEMU tree.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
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
    /// Endpoints for the SIL and QMP servers of a new QEMU.
    #[cfg(unix)]
    pub fn pair(dir: &Path) -> io::Result<(Endpoint, Endpoint)> {
        Ok((Endpoint::Unix(dir.join("sil.sock")), Endpoint::Unix(dir.join("qmp.sock"))))
    }

    /// Endpoints for the SIL and QMP servers of a new QEMU. The ports are free
    /// now; both are held until both are known, so they differ.
    #[cfg(not(unix))]
    pub fn pair(_dir: &Path) -> io::Result<(Endpoint, Endpoint)> {
        let a = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let b = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        Ok((Endpoint::Tcp(a.local_addr()?.to_string()), Endpoint::Tcp(b.local_addr()?.to_string())))
    }

    /// The options of a QEMU `-chardev socket` that listens here.
    pub fn chardev(&self) -> String {
        match self {
            Endpoint::Unix(p) => format!("path={},server=on,wait=off", p.display()),
            Endpoint::Tcp(a) => {
                let (host, port) = a.rsplit_once(':').unwrap_or((a, ""));
                // Lockstep sends one short line at a time.
                format!("host={host},port={port},server=on,wait=off,nodelay=on")
            }
        }
    }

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

    /// Connects, waiting up to 5 s for the server to come up.
    pub fn connect(&self) -> Result<Stream, String> {
        let start = Instant::now();
        loop {
            match self.try_connect() {
                Ok(s) => return Ok(s),
                Err(e) if start.elapsed() >= Duration::from_secs(5) => return Err(format!("{self}: {e}")),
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
    fn tcp_chardev() {
        let e = Endpoint::Tcp("127.0.0.1:5744".into());
        assert_eq!(e.chardev(), "host=127.0.0.1,port=5744,server=on,wait=off,nodelay=on");
        assert_eq!(e.to_string(), "tcp:127.0.0.1:5744");
        assert!(e.check().is_ok());
    }

    #[test]
    fn pair_connects() {
        let (a, b) = Endpoint::pair(&std::env::temp_dir()).unwrap();
        assert_ne!(a, b);
        if let Endpoint::Tcp(addr) = &a {
            let l = std::net::TcpListener::bind(addr).unwrap();
            let mut s = a.connect().unwrap();
            s.write_all(b"x").unwrap();
            let mut buf = [0u8];
            l.accept().unwrap().0.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"x");
        }
    }
}
