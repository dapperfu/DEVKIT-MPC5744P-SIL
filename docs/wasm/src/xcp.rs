//! The XCP client on `vcan0`: the connection of xcp-client to the board.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use xcp_a2l::transport::Link;
use xcp_a2l::Module;
use xcp_client::session::{Command, Session};
use xcp_proto::transport::{CanDriver, CanFrame, CanTransport};

use crate::sim::Machine;

/// A connection from the client to `vcan0`. While it waits for an answer, the
/// simulation runs, as nothing else in the page can do it.
struct Port {
    machine: Arc<Mutex<Machine>>,
    arrival: Duration,
}

fn time(t: sim_kernel::SimTime) -> Duration {
    Duration::from_nanos(t.0 / 1000)
}

impl CanDriver for Port {
    fn send(&mut self, frame: &CanFrame) -> io::Result<()> {
        let mut m = self.machine.lock().unwrap();
        m.send_data(frame.id, frame.extended, &frame.data).map_err(io::Error::other)
    }

    fn recv(&mut self, timeout: Duration) -> io::Result<Option<CanFrame>> {
        let mut m = self.machine.lock().unwrap();
        let end = time(m.now()) + timeout;
        loop {
            if let Some(f) = m.vcan.received() {
                self.arrival = time(f.time);
                return Ok(Some(CanFrame { id: f.id, extended: f.extended, data: f.data }));
            }
            if time(m.now()) >= end {
                return Ok(None);
            }
            m.run_ahead().map_err(io::Error::other)?;
        }
    }

    fn now(&self) -> Duration {
        time(self.machine.lock().unwrap().now())
    }

    fn arrival(&self) -> Duration {
        self.arrival
    }
}

/// A session for the board, described by `module` from the file `name`.
pub fn session(machine: &Arc<Mutex<Machine>>, name: &str, module: Module) -> Session {
    let machine = Arc::clone(machine);
    let mut s = Session::in_step(Box::new(move |_, _, opts| {
        machine.lock().unwrap().vcan.listen();
        Ok(Box::new(CanTransport {
            driver: Port { machine: Arc::clone(&machine), arrival: Duration::ZERO },
            tx_id: opts.cto_id,
            rx_id: opts.dto_id,
            extended: opts.extended,
            pad: true,
        }))
    }));
    s.kind = "CAN".into();
    s.target = "vcan0, the CAN bus in this page".into();
    describe(&mut s, name, module);
    s
}

/// Takes the description of the server from `module`.
pub fn describe(s: &mut Session, name: &str, module: Module) {
    let _ = s.tx.send(Command::Lost);
    s.step();
    for t in &module.transports {
        if let Link::Can { cro_id, dto_id, extended } = t.link {
            s.cto_id = format!("0x{cro_id:X}");
            s.dto_id = format!("0x{dto_id:X}");
            s.extended = extended;
            break;
        }
    }
    s.set_module(PathBuf::from(name), module);
}

/// The variables in an ELF file, and what the reader could not find out.
pub fn module_of(name: &str, elf: &[u8]) -> (Module, Vec<String>) {
    match xcp_a2l::generate_from_elf(name.trim_end_matches(".elf"), elf) {
        Ok(g) => (g.module, g.warnings),
        // The client takes its own demo server's variables if it has none.
        Err(e) => (xcp_a2l::module_from_symbols("none", &[]), vec![e]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::PROGRAMS;
    use xcp_client::session::ConnectOpts;

    fn connect(program: &str) -> (Arc<Mutex<Machine>>, Session) {
        let p = PROGRAMS.iter().find(|p| p.name == program).unwrap();
        let mut m = Machine::new();
        m.load(p.name, p.elf.to_vec());
        for _ in 0..50 {
            m.step();
        }
        let m = Arc::new(Mutex::new(m));
        let (module, _) = module_of(p.name, p.elf);
        let mut s = session(&m, p.name, module.clone());
        let opts: ConnectOpts = s.opts().unwrap();
        let _ = s.tx.send(Command::Connect { kind: s.kind.clone(), target: String::new(), module: Box::new(module), opts });
        s.step();
        assert!(s.connected(), "{program}: {:?}", s.shared.lock().unwrap().log);
        (m, s)
    }

    fn run(m: &Arc<Mutex<Machine>>, s: &mut Session, ms: u32) {
        for _ in 0..ms {
            m.lock().unwrap().step();
            s.step();
        }
    }

    fn calibration(s: &Session, name: &str) -> (usize, Option<f64>) {
        let g = s.shared.lock().unwrap();
        let i = g.module.as_ref().unwrap().characteristics.iter().position(|c| c.name == name).unwrap();
        (i, g.cal_read[i])
    }

    #[test]
    fn calibrations_of_the_programs_are_read() {
        for (program, count) in [("Blink5", 15), ("Turn_Signal", 1), ("Fault_Manager", 1), ("Buttons_Pot_CAN", 0)] {
            let (_, s) = connect(program);
            let g = s.shared.lock().unwrap();
            assert!(g.cal_read.len() >= count, "{program}: {}", g.cal_read.len());
            assert!(g.cal_read.iter().all(Option::is_some), "{program}: {:?}", g.log);
        }
    }

    #[test]
    fn a_calibration_changes_what_the_board_does() {
        let (m, mut s) = connect("Blink5");
        let (i, on) = calibration(&s, "J1_04_enabled");
        assert_eq!(on, Some(1.0));
        let lit = |m: &Arc<Mutex<Machine>>, s: &mut Session| (0..1500).any(|_| { run(m, s, 1); m.lock().unwrap().lights.j1[0] });
        assert!(lit(&m, &mut s));
        let _ = s.tx.send(Command::Write { index: i, text: "0".into() });
        run(&m, &mut s, 1100);
        assert_eq!(calibration(&s, "J1_04_enabled").1, Some(0.0));
        assert!(!lit(&m, &mut s));
    }

    #[test]
    fn measurements_arrive_with_virtual_time() {
        let (m, mut s) = connect("Buttons_Pot_CAN");
        let _ = s.tx.send(Command::Start { selected: vec![0, 1, 2] });
        run(&m, &mut s, 1000);
        let g = s.shared.lock().unwrap();
        assert!(g.daq_running, "{:?}", g.log);
        let points = &g.samples[&0];
        let span = points.last().unwrap()[0] - points[0][0];
        assert!(points.len() > 5 && (0.8..1.01).contains(&span), "{} in {span} s", points.len());
        assert!(points.windows(2).all(|p| p[0][0] < p[1][0]));
    }

    #[test]
    fn a_stopped_or_silent_board_gives_an_error_soon() {
        let (m, mut s) = connect("Blink5");
        m.lock().unwrap().running = false;
        let _ = s.tx.send(Command::Status);
        s.step();
        let log = s.shared.lock().unwrap().log.last().cloned().unwrap();
        assert!(log.contains("stopped"), "{log}");
        // Nobody answers on this identifier.
        m.lock().unwrap().running = true;
        s.cto_id = "0x123".into();
        let opts = s.opts().unwrap();
        let module = s.shared.lock().unwrap().module.clone().unwrap();
        let _ = s.tx.send(Command::Lost);
        let _ = s.tx.send(Command::Connect { kind: "CAN".into(), target: String::new(), module: Box::new(module), opts });
        let t = m.lock().unwrap().now().0;
        s.step();
        assert!(!s.connected());
        assert!(m.lock().unwrap().now().0 - t < 1_200_000_000_000);
    }

    #[test]
    fn a_file_without_variables_gives_none() {
        let (module, warnings) = module_of("x.elf", b"not an elf");
        assert!(module.measurements.is_empty() && module.characteristics.is_empty() && !warnings.is_empty());
    }
}
