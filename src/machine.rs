//! The simulated board: e200-rs in this process, or an `e200-sim serve` that
//! already runs. The harness thread in main.rs advances either in 1 ms quanta.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use e200_debug::gdb::{GdbStub, Status, DEFAULT_SLICE};
use serde_json::{json, Value};
use sim_kernel::SimTime;
use sim_mcu::control::{CanFrame, SimControl};
use sim_native::can::CanBridge;
use sim_native::{listen_tcp, Adapter, Exposure};
use sim_nets::Drive;

use crate::chip::{input, Chip, Lights, BOARD, D7, DEVICE, J1_LEDS, J1_RETURN, SOURCE, UNMODELED};
use crate::hostcan;
use crate::link::{Endpoint, Stream};

/// How long a stopped debugger is listened to before the window gets a turn.
const IDLE: Duration = Duration::from_millis(20);
const PS_PER_NS: u64 = 1000;

pub trait Machine {
    /// Virtual time in ns.
    fn now(&self) -> u64;
    /// Advances to `until` (ns). False if it is not there yet because a
    /// debugger holds the target; an error if the simulation has ended.
    fn run(&mut self, until: u64) -> Result<bool, String>;
    /// Called while the window holds the simulation: answers a debugger.
    fn idle(&mut self) -> Result<(), String>;
    /// `part:SW1` 0/1, `part:RV1` 0..4095.
    fn drive(&mut self, part: &str, value: u32) -> Result<(), String>;
    fn lights(&mut self) -> Result<Lights, String>;
    /// The CAN frames since the last call.
    fn frames(&mut self) -> Result<Vec<CanFrame>, String>;
    /// Puts a frame from outside on the board's CAN bus.
    fn send(&mut self, frame: CanFrame) -> Result<(), String>;
    /// Also takes a debugger from this port, which does not block.
    fn debug_on(&mut self, port: TcpListener);
    /// Something the user should know, once.
    fn note(&mut self) -> Option<String>;
}

/// e200-rs in this process.
pub struct Local {
    chip: Chip,
    can: Option<CanBridge<hostcan::Port>>,
    /// Bridge problems at which the next note is due.
    can_due: u64,
    gdb: Option<TcpListener>,
    /// The port of the Debugger pane.
    pane: Option<TcpListener>,
    debugger: Option<(TcpStream, GdbStub)>,
}

impl Local {
    /// Loads the ELF. A debugger can connect to `gdb` on 127.0.0.1 at any time.
    pub fn new(elf: &Path, can: Option<hostcan::Port>, gdb: Option<u16>) -> Result<Self, String> {
        let bytes = std::fs::read(elf).map_err(|e| format!("{}: {e}", elf.display()))?;
        let chip = Chip::new(&bytes).map_err(|e| format!("{}: {e}", elf.display()))?;
        let gdb = gdb
            .map(|port| {
                let l = listen_tcp(("127.0.0.1", port), Exposure::Loopback)?;
                l.set_nonblocking(true)?;
                Ok(l)
            })
            .transpose()
            .map_err(|e: std::io::Error| format!("GDB server on port {}: {e}", gdb.unwrap_or(0)))?;
        Ok(Self {
            can: can.map(|port| CanBridge::new(port, &chip.network, None)),
            can_due: 1,
            chip,
            gdb,
            pane: None,
            debugger: None,
        })
    }

    /// Takes a waiting debugger. It finds the target stopped.
    fn accept(&mut self) -> Result<(), String> {
        if self.debugger.is_some() {
            return Ok(());
        }
        let Some((stream, _)) = [&self.pane, &self.gdb].into_iter().flatten().find_map(|l| l.accept().ok()) else {
            return Ok(());
        };
        let set = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_nodelay(true))
            .and_then(|()| stream.set_read_timeout(Some(IDLE)))
            .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(5))));
        if set.is_ok() {
            let stub = GdbStub::new(&self.chip.sim, DEVICE).map_err(|e| e.to_string())?;
            self.debugger = Some((stream, stub));
        }
        Ok(())
    }

    /// One exchange with the debugger. With `until` a running target also
    /// runs one slice, at most to there.
    fn attend(&mut self, until: Option<SimTime>) -> Result<(), String> {
        let Some((stream, stub)) = &mut self.debugger else {
            return Ok(());
        };
        let running = stub.status() == Status::Running;
        let mut buffer = [0; 4096];
        // Wait for a stopped target's next command, but not for a running one's.
        let read = stream.set_nonblocking(running && until.is_some()).and_then(|()| stream.read(&mut buffer));
        let n = match read {
            Ok(0) => None,
            Ok(n) => Some(n),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => Some(0),
            Err(_) => None,
        };
        let mut alive = n.is_some();
        if let Some(n) = n {
            let mut out = stub.receive(&mut self.chip.sim, &buffer[..n]);
            if let Some(until) = until {
                stub.slice = SimTime(until.0.saturating_sub(self.chip.sim.now().0).clamp(1, DEFAULT_SLICE.0));
                out.extend(stub.poll(&mut self.chip.sim));
            }
            alive = stream.set_nonblocking(false).and_then(|()| stream.write_all(&out)).is_ok();
        }
        let status = stub.status();
        if !alive || matches!(status, Status::Detached | Status::Killed) {
            stub.release(&mut self.chip.sim);
            self.debugger = None;
        }
        if status == Status::Killed {
            return Err("ended by the debugger".into());
        }
        Ok(())
    }
}

impl Machine for Local {
    fn now(&self) -> u64 {
        self.chip.now().0 / PS_PER_NS
    }

    fn run(&mut self, until: u64) -> Result<bool, String> {
        if let Some(can) = &mut self.can {
            can.pump(&mut self.chip.sim);
        }
        let until = SimTime(until * PS_PER_NS);
        self.accept()?;
        while self.debugger.is_some() && self.chip.now() < until {
            self.attend(Some(until))?;
            if self.debugger.as_ref().is_some_and(|d| d.1.status() == Status::Stopped) {
                return Ok(false);
            }
        }
        if self.chip.now() < until {
            self.chip.run(until)?;
        }
        Ok(true)
    }

    fn idle(&mut self) -> Result<(), String> {
        self.accept()?;
        self.attend(None)
    }

    fn drive(&mut self, part: &str, value: u32) -> Result<(), String> {
        self.chip.drive(part, value)
    }

    fn lights(&mut self) -> Result<Lights, String> {
        self.chip.lights()
    }

    fn frames(&mut self) -> Result<Vec<CanFrame>, String> {
        self.chip.frames()
    }

    fn send(&mut self, frame: CanFrame) -> Result<(), String> {
        let frame = CanFrame { time: self.chip.now(), ..frame };
        self.chip.sim.can_send(&self.chip.network, frame).map_err(|e| e.to_string())
    }

    fn debug_on(&mut self, port: TcpListener) {
        self.pane = Some(port);
    }

    fn note(&mut self) -> Option<String> {
        if let Some(can) = &self.can {
            let s = can.stats();
            let problems = s.dropped_in + s.dropped_out + s.errors;
            if problems >= self.can_due {
                // Doubles, so that a dead interface does not fill the status line.
                self.can_due = problems * 2;
                return Some(format!(
                    "CAN: {problems} frames or reads failed, last: {}",
                    s.last_error.as_deref().unwrap_or("frames came too fast")
                ));
            }
        }
        self.chip.unmodeled().then(|| UNMODELED.into())
    }
}

/// `e200-sim serve`, over its SIL protocol version 1 (docs/protocol.md in e200-rs).
pub struct Remote {
    reader: BufReader<Stream>,
    writer: Stream,
    id: u64,
    device: String,
    /// ps
    now: u64,
    cursor: String,
}

impl Remote {
    pub fn attach(at: &Endpoint, quit: &dyn Fn() -> bool) -> Result<Self, String> {
        at.check()?;
        let writer = at.connect(quit)?;
        let reader = BufReader::new(writer.try_clone().map_err(|e| e.to_string())?);
        let mut r = Self {
            reader,
            writer,
            id: 0,
            device: String::new(),
            now: 0,
            cursor: "0".into(),
        };
        r.ask("HELLO", json!({"versions": [1]}))?;
        let about = r.ask("DESCRIBE", json!({}))?;
        let device = &about["config"]["devices"][0];
        let board = device["board"].as_str().unwrap_or("no board");
        if !board.starts_with(BOARD) {
            return Err(format!("{at} simulates {board}, not {BOARD}"));
        }
        r.device = device["name"].as_str().unwrap_or(DEVICE).to_string();
        let ready = r.ask("READY", json!({}))?;
        r.now = time(&ready)?;
        Ok(r)
    }

    fn ask(&mut self, op: &str, params: Value) -> Result<Value, String> {
        self.id += 1;
        let id = self.id.to_string();
        let mut line = json!({"v": 1, "id": id, "op": op, "params": params}).to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).map_err(|e| format!("e200-sim: {e}"))?;
        line.clear();
        if self.reader.read_line(&mut line).map_err(|e| format!("e200-sim: {e}"))? == 0 {
            return Err("e200-sim closed the connection".into());
        }
        let mut reply: Value = serde_json::from_str(&line).map_err(|e| format!("e200-sim: {e}"))?;
        if reply["ok"] == true {
            return Ok(reply["result"].take());
        }
        let error = &reply["error"];
        Err(format!(
            "e200-sim: {op}: {} ({})",
            error["message"].as_str().unwrap_or(&line),
            error["code"].as_str().unwrap_or("error")
        ))
    }
}

/// Times and counts are decimal strings in the protocol.
fn time(v: &Value) -> Result<u64, String> {
    v["time"].as_str().and_then(|t| t.parse().ok()).ok_or_else(|| format!("e200-sim: no time in {v}"))
}

fn frame(v: &Value) -> Option<CanFrame> {
    let is = |name: &str| v[name].as_bool().unwrap_or(false);
    let hex = v["data"].as_str()?;
    let data = (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(CanFrame {
        time: SimTime(time(v).ok()?),
        id: u32::try_from(v["id"].as_u64()?).ok()?,
        extended: is("extended"),
        remote: is("remote"),
        fd: is("fd"),
        brs: is("brs"),
        esi: is("esi"),
        data,
        source: v["source"].as_str().unwrap_or_default().into(),
    })
}

impl Machine for Remote {
    fn now(&self) -> u64 {
        self.now / PS_PER_NS
    }

    fn run(&mut self, until: u64) -> Result<bool, String> {
        let r = self.ask("RUN_UNTIL", json!({"until": (until * PS_PER_NS).to_string()}))?;
        self.now = time(&r)?;
        match r["stop"]["reason"].as_str() {
            Some("time_reached") => Ok(true),
            reason => Err(format!(
                "stopped: {} {}",
                reason.unwrap_or("no reason given"),
                r["stop"]["message"].as_str().unwrap_or_default()
            )),
        }
    }

    fn idle(&mut self) -> Result<(), String> {
        std::thread::sleep(IDLE);
        Ok(())
    }

    fn drive(&mut self, part: &str, value: u32) -> Result<(), String> {
        let Some((name, drive)) = input(part, value) else {
            return Ok(());
        };
        let endpoint = format!("{}.{name}", self.device);
        match drive {
            Drive::Released => self.ask("RELEASE", json!({"source": SOURCE, "endpoint": endpoint})),
            Drive::Active { level: sim_nets::Level::Analog(uv), .. } => self.ask(
                "DRIVE",
                json!({"source": SOURCE, "endpoint": endpoint, "drive": {"state": "analog", "microvolts": uv.to_string()}}),
            ),
            Drive::Active { .. } => {
                self.ask("DRIVE", json!({"source": SOURCE, "endpoint": endpoint, "drive": {"state": "high"}}))
            }
        }
        .map(|_| ())
    }

    fn lights(&mut self) -> Result<Lights, String> {
        let names = D7.into_iter().chain(J1_LEDS.iter().map(|l| l.0)).chain([J1_RETURN]);
        let endpoints: Vec<String> = names.map(|n| format!("{}.{n}", self.device)).collect();
        let r = self.ask("OBSERVE", json!({"endpoints": endpoints}))?;
        let seen = &r["observations"];
        let mut l = Lights::default();
        for (i, on) in l.d7.iter_mut().enumerate() {
            *on = seen[i]["led"] == "on";
        }
        for (i, high) in l.j1.iter_mut().enumerate() {
            *high = seen[D7.len() + i]["state"] == "high";
        }
        l.j1_return_low = seen[D7.len() + l.j1.len()]["state"] == "low";
        Ok(l)
    }

    fn frames(&mut self) -> Result<Vec<CanFrame>, String> {
        let network = format!("{}.CAN0", self.device);
        let r = self.ask("CAN_RECEIVE", json!({"network": network, "cursor": self.cursor}))?;
        if let Some(next) = r["next"].as_str() {
            self.cursor = next.into();
        }
        Ok(r["frames"].as_array().into_iter().flatten().filter_map(frame).collect())
    }

    fn send(&mut self, f: CanFrame) -> Result<(), String> {
        let network = format!("{}.CAN0", self.device);
        let data: String = f.data.iter().map(|b| format!("{b:02x}")).collect();
        self.ask("CAN_SEND", json!({"network": network, "id": f.id, "extended": f.extended, "data": data})).map(|_| ())
    }

    /// Its debugger is up to the server.
    fn debug_on(&mut self, _port: TcpListener) {}

    fn note(&mut self) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The demo's three tasks each light their colour at once, then blink it.
    #[test]
    fn hello_world_blinks() {
        let Some(elf) = crate::tests::demo() else { return };
        let mut m = Local::new(&elf, None, None).unwrap();
        m.drive("part:RV1", 2048).unwrap();
        m.drive("part:SW1", 1).unwrap();
        assert_eq!(m.lights().unwrap().d7, [false; 3]);
        let mut seen = Vec::new();
        for ms in 1..=3100 {
            assert!(m.run(ms * 1_000_000).unwrap());
            assert_eq!(m.now(), ms * 1_000_000);
            let now = m.lights().unwrap().d7;
            if seen.last().map(|s: &(u64, [bool; 3])| s.1) != Some(now) {
                seen.push((ms, now));
            }
        }
        assert!(seen.iter().any(|(ms, d7)| *ms < 100 && *d7 == [true; 3]), "{seen:?}");
        assert!(seen.len() > 3, "{seen:?}");
    }

    #[test]
    fn frames_of_the_protocol() {
        let v = json!({"time": "5000", "id": 288, "data": "0a0B", "source": "dut.CAN_0"});
        let f = frame(&v).unwrap();
        assert_eq!((f.time, f.id, f.data), (SimTime(5000), 288, vec![0x0A, 0x0B]));
        assert!(frame(&json!({"time": "5000", "id": 288, "data": "zz"})).is_none());
    }
}
