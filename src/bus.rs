//! The XCP pane's connection to the board: straight onto the simulated CAN
//! bus, in virtual time. No CAN interface of the host is involved, and a
//! target that a debugger holds is not a server that does not answer.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sim_kernel::SimTime;
use sim_mcu::control::CanFrame;
use xcp_a2l::Module;
use xcp_client::session::Session;
use xcp_proto::transport::{CanDriver, CanFrame as XcpFrame, CanTransport};

/// e200-rs wants outside names to start like this.
const NAME: &str = "external.xcp";
/// Frames kept for a client that does not take them.
const WAITING: usize = 8192;
/// Waits up to this long are for samples, not for an answer, so they also end
/// in wall time. That keeps the client responsive while the board stands still.
const LISTEN: Duration = Duration::from_millis(20);

#[derive(Default)]
struct State {
    /// Virtual time in ns.
    now: u64,
    to_board: Vec<CanFrame>,
    from_board: VecDeque<CanFrame>,
    /// The simulation has ended.
    closed: bool,
}

/// Joins the harness thread, which owns the simulation, to the client's.
#[derive(Default)]
pub struct Bus {
    state: Mutex<State>,
    cv: Condvar,
}

impl Bus {
    /// The frames that the client wants to send.
    pub fn take(&self) -> Vec<CanFrame> {
        std::mem::take(&mut self.state.lock().expect("bus lock").to_board)
    }

    /// Tells the client the time and the frames that have passed on the bus.
    pub fn give(&self, now: u64, frames: &[CanFrame]) {
        let mut s = self.state.lock().expect("bus lock");
        s.now = now;
        s.from_board.extend(frames.iter().filter(|f| f.source != NAME && !f.remote).cloned());
        let excess = s.from_board.len().saturating_sub(WAITING);
        s.from_board.drain(..excess);
        self.cv.notify_all();
    }

    /// Ends every wait: the board is gone.
    pub fn close(&self) {
        self.state.lock().expect("bus lock").closed = true;
        self.cv.notify_all();
    }
}

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the simulation is off")
}

struct Port {
    bus: Arc<Bus>,
    arrival: Duration,
}

impl CanDriver for Port {
    fn send(&mut self, f: &XcpFrame) -> io::Result<()> {
        let mut s = self.bus.state.lock().expect("bus lock");
        if s.closed {
            return Err(gone());
        }
        s.to_board.push(CanFrame {
            time: SimTime::ZERO,
            id: f.id,
            extended: f.extended,
            remote: false,
            fd: false,
            brs: false,
            esi: false,
            data: f.data.clone(),
            source: NAME.into(),
        });
        Ok(())
    }

    fn recv(&mut self, timeout: Duration) -> io::Result<Option<XcpFrame>> {
        let start = Instant::now();
        let mut s = self.bus.state.lock().expect("bus lock");
        let end = s.now + timeout.as_nanos() as u64;
        loop {
            if let Some(f) = s.from_board.pop_front() {
                self.arrival = Duration::from_nanos(f.time.0 / 1000);
                return Ok(Some(XcpFrame { id: f.id, extended: f.extended, data: f.data }));
            }
            if s.closed {
                drop(s);
                // The client asks again at once.
                std::thread::sleep(LISTEN);
                return Err(gone());
            }
            if s.now >= end || (timeout <= LISTEN && start.elapsed() >= LISTEN) {
                return Ok(None);
            }
            s = self.bus.cv.wait_timeout(s, LISTEN).expect("bus lock").0;
        }
    }

    fn now(&self) -> Duration {
        Duration::from_nanos(self.bus.state.lock().expect("bus lock").now)
    }

    fn arrival(&self) -> Duration {
        self.arrival
    }
}

/// The bus of the simulation that runs now. A restart puts a new one in.
pub type Current = Arc<Mutex<Arc<Bus>>>;

/// A client session for the board. Its time axis is the virtual time.
pub fn session(current: &Current, elf: &Path, a2l: Option<&Path>, ids: (u32, u32)) -> Session {
    let current = Arc::clone(current);
    let mut s = Session::threaded(Box::new(move |_, _, opts| {
        let bus = Arc::clone(&current.lock().expect("bus lock"));
        // Only what comes from now on is for this connection.
        bus.state.lock().expect("bus lock").from_board.clear();
        Ok(Box::new(CanTransport {
            driver: Port { bus, arrival: Duration::ZERO },
            tx_id: opts.cto_id,
            rx_id: opts.dto_id,
            extended: opts.extended,
            pad: true,
        }))
    }));
    s.kind = "CAN".into();
    s.target = "the simulated CAN bus".into();
    s.cto_id = format!("0x{:X}", ids.0);
    s.dto_id = format!("0x{:X}", ids.1);
    s.shared.lock().expect("xcp lock").origin = Some(Duration::ZERO);
    describe(&mut s, elf, a2l);
    s
}

/// Takes the variables from the A2L file or, without one, from the debug
/// information in the ELF file.
pub fn describe(s: &mut Session, elf: &Path, a2l: Option<&Path>) {
    let (path, module) = match module(elf, a2l) {
        Ok(m) => m,
        Err(e) => {
            s.shared.lock().expect("xcp lock").log(e);
            // The client takes its own demo server's variables if it has none.
            (elf.to_path_buf(), xcp_a2l::module_from_symbols("none", &[]))
        }
    };
    let names = |m: &Module| -> Vec<String> {
        let c = m.characteristics.iter().map(|c| c.name.clone());
        m.measurements.iter().map(|m| m.name.clone()).chain(c).collect()
    };
    let before = s.shared.lock().expect("xcp lock").module.as_ref().map(&names);
    let (selected, axes) = (s.selected.clone(), s.axes.clone());
    let same = before.is_some_and(|b| b == names(&module));
    s.set_module(path, module);
    // The same program again: what was chosen for the plot stays.
    if same {
        (s.selected, s.axes) = (selected, axes);
    }
}

fn module(elf: &Path, a2l: Option<&Path>) -> Result<(PathBuf, Module), String> {
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    if let Some(a) = a2l {
        let text = read(a)?;
        let m = Module::parse(&String::from_utf8_lossy(&text)).map_err(|e| format!("{}: {e}", a.display()))?;
        return Ok((a.to_path_buf(), m));
    }
    let name = elf.file_stem().unwrap_or_default().to_string_lossy();
    let g = xcp_a2l::generate_from_elf(&name, &read(elf)?)?;
    Ok((elf.to_path_buf(), g.module))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(bus: &Arc<Bus>) -> Port {
        Port { bus: Arc::clone(bus), arrival: Duration::ZERO }
    }

    fn frame(source: &str, ns: u64) -> CanFrame {
        CanFrame {
            time: SimTime(ns * 1000),
            id: 0x7E1,
            extended: false,
            remote: false,
            fd: false,
            brs: false,
            esi: false,
            data: vec![1],
            source: source.into(),
        }
    }

    #[test]
    fn frames_carry_virtual_time() {
        let bus = Arc::new(Bus::default());
        let mut p = port(&bus);
        bus.give(5_000_000, &[frame(NAME, 1), frame("dut.CAN_0", 4_000_000)]);
        assert_eq!(p.recv(Duration::ZERO).unwrap().unwrap().data, [1]);
        assert_eq!(p.arrival(), Duration::from_millis(4));
        assert_eq!(p.now(), Duration::from_millis(5));
        assert!(p.recv(Duration::ZERO).unwrap().is_none());
    }

    /// A held target gives no timeout, however long it is held.
    #[test]
    fn an_answer_is_awaited_in_virtual_time() {
        let bus = Arc::new(Bus::default());
        let mut p = port(&bus);
        let t = std::thread::spawn(move || p.recv(Duration::from_millis(100)).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!t.is_finished());
        bus.give(100_000_000, &[]);
        assert!(t.join().unwrap().is_none());
        // Listening for samples does end.
        assert!(port(&bus).recv(LISTEN).unwrap().is_none());
    }

    #[test]
    fn the_end_of_the_board_ends_a_wait() {
        let bus = Arc::new(Bus::default());
        let mut p = port(&bus);
        let t = std::thread::spawn(move || p.recv(Duration::from_secs(1)).is_err());
        std::thread::sleep(Duration::from_millis(30));
        bus.close();
        assert!(t.join().unwrap());
        assert!(port(&bus).send(&XcpFrame { id: 1, extended: false, data: vec![] }).is_err());
    }
}
