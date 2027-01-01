//! The debugging tools that open beside the board: xcp-client, on the
//! simulated CAN bus, and Periscope, the LLDB front end, on the simulated
//! processor.

use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use xcp_client::session::Command;
use xcp_client::ui::{Tab, XcpApp};

use crate::bus::{self, Bus};
use crate::HIST_S;

/// Whether this system has the Debugger pane.
pub const DEBUGGER: bool = cfg!(target_os = "linux");

/// Beside the board, the tools stand side by side from this width on, in
/// points, else one above the other.
const SIDE_BY_SIDE: f32 = 1000.0;

/// How often the server is asked: a program that has just started may not
/// listen yet.
const TRIES: u32 = 3;

struct Xcp {
    app: XcpApp,
    bus: bus::Current,
    /// Connects left to try, once the last one has failed.
    tries: u32,
    asked: bool,
    /// Start DAQ again once connected: it ran before a restart.
    daq: bool,
}

impl Xcp {
    /// Connects by itself: the server is the program on the board.
    fn poll(&mut self) {
        let s = &self.app.sessions[0];
        let g = s.shared.lock().expect("xcp lock");
        if g.status.starts_with("connected") {
            self.tries = 0;
            if std::mem::take(&mut self.daq) {
                let on = s.selected.iter().enumerate().filter(|(_, on)| **on);
                let _ = s.tx.send(Command::Start { selected: on.map(|(i, _)| i).collect() });
            }
            return;
        }
        let failed = g.log.last().is_some_and(|l| l.starts_with("CONNECT failed"));
        if self.tries == 0 || (self.asked && !failed) {
            return;
        }
        let (Some(module), Ok(opts)) = (g.module.clone(), s.opts()) else { return };
        drop(g);
        if failed {
            // Not to be taken for the next answer.
            s.shared.lock().expect("xcp lock").log("CONNECT again".into());
        }
        self.tries -= 1;
        self.asked = true;
        let _ = s.tx.send(Command::Connect {
            kind: s.kind.clone(),
            target: s.target.clone(),
            module: Box::new(module),
            opts,
        });
    }
}

/// A view that fills the window while it is captured.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    Sil,
    Xcp,
    Lldb,
}

impl Screen {
    /// The end of the name of its file.
    pub fn suffix(self) -> &'static str {
        match self {
            Screen::Sil => "sil",
            Screen::Xcp => "xcp",
            Screen::Lldb => "lldb",
        }
    }
}

/// The part of the width that the XCP pane has beside the debugger, and the
/// width it was last applied to.
#[derive(Clone, Copy)]
struct Split {
    part: f32,
    of: f32,
}

impl Default for Split {
    fn default() -> Self {
        Self { part: 0.5, of: 0.0 }
    }
}

#[derive(Default)]
pub struct Panes {
    /// Without the board, and with it.
    splits: [Split; 2],
    xcp: Option<Xcp>,
    #[cfg(target_os = "linux")]
    debugger: Option<periscope::ui::App>,
    /// The tool is undocked: in a window of its own, while it is open.
    pub xcp_out: bool,
    pub debugger_out: bool,
}

/// A free port for the debugger, on this computer only.
#[cfg(target_os = "linux")]
fn listen() -> Result<(TcpListener, String), String> {
    let open = || {
        let l = TcpListener::bind("127.0.0.1:0")?;
        l.set_nonblocking(true)?;
        let at = l.local_addr()?.to_string();
        Ok((l, at))
    };
    open().map_err(|e: std::io::Error| format!("no port for the debugger: {e}"))
}

impl Panes {
    pub fn any(&self) -> bool {
        self.xcp_open() || self.debugger_open()
    }

    pub fn xcp_open(&self) -> bool {
        self.xcp.is_some()
    }

    pub fn open_xcp(&mut self, bus: &Arc<Bus>, elf: &Path, a2l: Option<&Path>, ids: (u32, u32)) {
        let current: bus::Current = Arc::new(Mutex::new(Arc::clone(bus)));
        let session = bus::session(&current, elf, a2l, ids);
        let mut app = XcpApp::new(vec![session], false);
        // It connects by itself, so the first screen is what the program has.
        let measures = app.sessions[0].shared.lock().expect("xcp lock").module.as_ref().is_some_and(|m| !m.measurements.is_empty());
        let first = if measures { Tab::Measure } else { Tab::Calibrate };
        if let Some(at) = app.dock.find_tab(&first) {
            let _ = app.dock.set_active_tab(at);
        }
        self.xcp = Some(Xcp {
            app,
            bus: current,
            tries: TRIES,
            asked: false,
            daq: false,
        });
    }

    pub fn close_xcp(&mut self) {
        if let Some(x) = self.xcp.take() {
            // The worker does this, then ends as the session is gone.
            let _ = x.app.sessions[0].tx.send(Command::Stop);
            let _ = x.app.sessions[0].tx.send(Command::Disconnect);
        }
    }

    /// The program was started again, or another one.
    pub fn xcp_restart(&mut self, bus: &Arc<Bus>, elf: &Path, a2l: Option<&Path>) {
        let Some(x) = &mut self.xcp else { return };
        *x.bus.lock().expect("bus lock") = Arc::clone(bus);
        let s = &mut x.app.sessions[0];
        x.daq |= s.shared.lock().expect("xcp lock").daq_running;
        let _ = s.tx.send(Command::Lost);
        // The worker may take a moment; until then this would look connected.
        s.shared.lock().expect("xcp lock").status = "disconnected".into();
        bus::describe(s, elf, a2l);
        x.daq &= s.selected.contains(&true);
        x.tries = TRIES;
        x.asked = false;
    }

    /// Lets the tools go on, drawn or not.
    pub fn poll(&mut self) {
        if let Some(x) = &mut self.xcp {
            x.poll();
        }
        #[cfg(target_os = "linux")]
        if let Some(d) = &mut self.debugger {
            d.poll();
        }
    }

    /// Whether a tool is open in the main window.
    pub fn docked(&self) -> bool {
        (self.xcp_open() && !self.xcp_out) || (self.debugger_open() && !self.debugger_out)
    }

    /// Draws the docked tools into the rest of `ui`. `window` is the time scale,
    /// in seconds, that the XCP plot shares with the one of the board. With the
    /// `board` beside them, they stand one above the other if there is no room.
    pub fn show(&mut self, ui: &mut egui::Ui, window: &mut f64, note: Option<&str>, board: bool) {
        show_note(ui, note);
        let xcp = self.xcp_open() && !self.xcp_out;
        let debugger = self.debugger_open() && !self.debugger_out;
        if xcp && debugger {
            if board && ui.available_width() < SIDE_BY_SIDE {
                egui::Panel::bottom("xcp_below")
                    .resizable(true)
                    .default_size(ui.available_height() * 0.45)
                    .min_size(160.0)
                    .show(ui, |ui| self.xcp_pane(ui, window));
            } else {
                // Each layout keeps the split it was given.
                let id = if board { "xcp" } else { "xcp_half" };
                let mut split = self.splits[usize::from(board)];
                let width = ui.available_width();
                let mut panel = egui::Panel::right(id).resizable(true).min_size(280.0);
                if split.of != width {
                    // egui keeps points: another window size, another width.
                    panel = panel.exact_size((width * split.part).max(280.0));
                }
                let drawn = panel.show(ui, |ui| self.xcp_pane(ui, window)).response.rect.width();
                if split.of == width {
                    split.part = drawn / width;
                }
                split.of = width;
                self.splits[usize::from(board)] = split;
            }
        } else if xcp {
            egui::CentralPanel::default().show(ui, |ui| self.xcp_pane(ui, window));
        }
        if debugger {
            egui::CentralPanel::default().show(ui, |ui| self.debugger_pane(ui));
        }
    }

    /// Draws one tool, docked or not, into the rest of `ui`.
    pub fn show_alone(&mut self, ui: &mut egui::Ui, window: &mut f64, note: Option<&str>, tool: Screen) {
        show_note(ui, note);
        egui::CentralPanel::default().show(ui, |ui| match tool {
            Screen::Xcp => self.xcp_pane(ui, window),
            Screen::Lldb => self.debugger_pane(ui),
            Screen::Sil => {}
        });
    }

    /// Draws the undocked tools, each in a window of its own. `of` names the
    /// program in the titles. The tool that is `away`, in the main window to be
    /// captured, leaves its window empty: without it, the window would close
    /// and lose its place.
    pub fn show_undocked(&mut self, ctx: &egui::Context, window: &mut f64, note: Option<&str>, of: &str, away: Option<Screen>) {
        if self.xcp_open() && self.xcp_out {
            let closed = own_window(ctx, "xcp_window", format!("XCP: {of}"), |ui| {
                if away != Some(Screen::Xcp) {
                    show_note(ui, note);
                    egui::CentralPanel::default().show(ui, |ui| self.xcp_pane(ui, window));
                }
            });
            self.xcp_out &= !closed;
        }
        if self.debugger_open() && self.debugger_out {
            let closed = own_window(ctx, "debugger_window", format!("Debugger: {of}"), |ui| {
                if away != Some(Screen::Lldb) {
                    show_note(ui, note);
                    egui::CentralPanel::default().show(ui, |ui| self.debugger_pane(ui));
                }
            });
            self.debugger_out &= !closed;
        }
    }

    fn xcp_pane(&mut self, ui: &mut egui::Ui, window: &mut f64) {
        let close = header(ui, "XCP", &mut self.xcp_out);
        if let Some(x) = &mut self.xcp {
            x.app.window_s = *window;
            x.app.show(ui);
            *window = x.app.window_s.min(HIST_S);
        }
        if close {
            self.close_xcp();
        }
    }

    fn debugger_pane(&mut self, ui: &mut egui::Ui) {
        let close = header(ui, "Debugger", &mut self.debugger_out);
        #[cfg(target_os = "linux")]
        if let Some(d) = &mut self.debugger {
            d.show(ui);
        }
        if close {
            self.close_debugger();
        }
    }
}

fn show_note(ui: &mut egui::Ui, note: Option<&str>) {
    if let Some(note) = note {
        egui::Panel::top("note").show(ui, |ui| ui.colored_label(ui.visuals().warn_fg_color, note));
    }
}

/// The name of a tool, Undock or Dock, and whether ✕ was clicked.
fn header(ui: &mut egui::Ui, name: &str, out: &mut bool) -> bool {
    ui.horizontal(|ui| {
        ui.strong(name);
        let (label, about) = if *out {
            ("Dock", "Put this back into the main window")
        } else {
            ("Undock", "Move this to a window of its own")
        };
        if ui.button(label).on_hover_text(about).clicked() {
            *out = !*out;
        }
        ui.button("✕").on_hover_text("Close (reopen from the toolbar or View)").clicked()
    })
    .inner
}

/// Draws into a window of the desktop. Returns whether the user closed it.
fn own_window(ctx: &egui::Context, id: &str, title: String, mut draw: impl FnMut(&mut egui::Ui)) -> bool {
    let builder = egui::ViewportBuilder::default().with_title(title).with_inner_size([960.0, 720.0]);
    ctx.show_viewport_immediate(egui::ViewportId::from_hash_of(id), builder, |ui, _| {
        draw(ui);
        ui.ctx().input(|i| i.viewport().close_requested())
    })
}

#[cfg(target_os = "linux")]
impl Panes {
    pub fn debugger_open(&self) -> bool {
        self.debugger.is_some()
    }

    /// Opens the debugger. The simulation has to take it from the port.
    pub fn open_debugger(&mut self, elf: &Path) -> Result<TcpListener, String> {
        let (port, at) = listen()?;
        self.debugger = Some(periscope::ui::App::embedded(elf, &at));
        Ok(port)
    }

    /// Ends LLDB. The simulation goes on without it.
    pub fn close_debugger(&mut self) {
        self.debugger = None;
    }

    /// The program is started again: the port for the open debugger.
    pub fn debugger_restart(&mut self, elf: &Path) -> Option<TcpListener> {
        let d = self.debugger.as_mut()?;
        let (port, at) = listen().ok()?;
        d.restart(elf, &at);
        Some(port)
    }

    /// Whether the simulation should wait for the debugger.
    pub fn attaching(&self) -> bool {
        self.debugger.as_ref().is_some_and(|d| d.attaching())
    }
}

#[cfg(not(target_os = "linux"))]
impl Panes {
    pub fn debugger_open(&self) -> bool {
        false
    }

    pub fn open_debugger(&mut self, _elf: &Path) -> Result<TcpListener, String> {
        Err("the debugger is only there on Linux".into())
    }

    pub fn close_debugger(&mut self) {}

    pub fn debugger_restart(&mut self, _elf: &Path) -> Option<TcpListener> {
        None
    }

    pub fn attaching(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CanBind, Session, Setup};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const LIMIT: Duration = Duration::from_secs(40);

    fn start(elf: &Path, debugger: Option<TcpListener>) -> Session {
        let elf = elf.to_path_buf();
        Session::start(Setup { elf, can: CanBind::Off, gdb: None, snoop: None, attach: None, rv1: 0, debugger })
    }

    /// Does what the window does between two frames until `done`.
    fn until(p: &mut Panes, s: &Session, what: &str, mut done: impl FnMut(&mut Panes) -> bool) {
        let start = Instant::now();
        while !done(p) {
            p.poll();
            if !p.attaching() {
                s.ctrl.update(|s| s.debug_wait = false);
            }
            let log = p.xcp.as_ref().map(|x| x.app.sessions[0].shared.lock().unwrap().log.clone());
            #[cfg(target_os = "linux")]
            let lldb = p.debugger.as_mut().map(|d| (d.debugger().state, d.debugger().status.clone(), d.debugger().location.clone(), d.debugger().console.clone()));
            #[cfg(not(target_os = "linux"))]
            let lldb = ();
            assert!(start.elapsed() < LIMIT, "{what}: {} {log:?} {lldb:?}", s.board.lock().unwrap().status);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn connected(p: &mut Panes) -> bool {
        p.xcp.as_ref().unwrap().app.sessions[0].connected()
    }

    /// The times of the samples of the first measurement.
    fn times(p: &Panes) -> Vec<f64> {
        let g = p.xcp.as_ref().unwrap().app.sessions[0].shared.lock().unwrap();
        g.samples.get(&0).map(|s| s.iter().map(|p| p[0]).collect()).unwrap_or_default()
    }

    #[test]
    fn xcp_measures_in_virtual_time_and_survives_a_reset() {
        let elf = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wasm/programs/Buttons_Pot_CAN_MPC5744P.elf");
        let mut p = Panes::default();
        let mut s = start(&elf, None);
        p.open_xcp(&s.bus, &elf, None, (0x7E0, 0x7E1));
        until(&mut p, &s, "connect", connected);
        {
            let x = p.xcp.as_mut().unwrap();
            let c = &mut x.app.sessions[0];
            c.selected[0] = true;
            c.shared.lock().unwrap().history_s = 0.5;
            c.tx.send(Command::Start { selected: vec![0] }).unwrap();
        }
        until(&mut p, &s, "samples", |p| times(p).last().zip(times(p).first()).is_some_and(|(b, a)| b - a > 0.4 && *b > 1.0));
        let t = times(&p);
        assert!(t.windows(2).all(|w| w[0] < w[1]));
        // The history is a time, and the axis is that of the board.
        assert!(t[t.len() - 1] - t[0] < 0.7, "{t:?}");
        assert!((s.board.lock().unwrap().t as f64 / 1e9 - t[t.len() - 1]).abs() < 0.5);

        // Reset: it connects and measures again by itself.
        s.end();
        let s = start(&elf, None);
        p.xcp_restart(&s.bus, &elf, None);
        until(&mut p, &s, "samples after the reset", |p| connected(p) && times(p).len() > 3);
        assert!(times(&p)[0] < 1.0 + t[0]);
        p.close_xcp();
    }

    /// LLDB attaches before the first instruction, stops in the program, and
    /// steps, while the XCP client stays connected.
    #[cfg(target_os = "linux")]
    #[test]
    fn debugger_and_xcp_together() {
        use periscope::debugger::State;
        let dir = PathBuf::from("/projects/DEVKIT-MPC5744P-Examples/examples/applications/FreeRTOS_XCP_MPC5744P");
        let from = dir.join("FreeRTOS_XCP_MPC5744P.elf");
        if !from.is_file() || !Path::new("/opt/e200-toolchain/lib/llvm").is_dir() {
            eprintln!("not run: the program or the LLVM toolchain is missing");
            return;
        }
        // A copy, so that no settings are written beside the program. Its
        // sources are reached through a link, under another name.
        let tmp = std::env::temp_dir().join(format!("sil-panes-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let elf = tmp.join("FreeRTOS_XCP_MPC5744P.elf");
        std::fs::copy(&from, &elf).unwrap();
        let link = tmp.join("src");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(dir.join("src"), &link).unwrap();
        let main_c = link.join("main.c");
        let text = std::fs::read_to_string(&main_c).unwrap();
        let line = text.lines().position(|l| l.contains("vTaskStartScheduler()")).unwrap() as u32 + 1;

        let mut p = Panes::default();
        drop(p.open_debugger(&elf).unwrap());
        p.debugger.as_mut().unwrap().debugger().settings.breakpoints.clear();
        let port = p.debugger_restart(&elf);
        let mut s = start(&elf, port);
        assert_eq!(s.board.lock().unwrap().t, 0);
        p.open_xcp(&s.bus, &elf, Some(&from.with_extension("a2l")), (0x7E0, 0x7E1));
        until(&mut p, &s, "load", |p| p.debugger.as_mut().unwrap().debugger().state == State::Loaded || !p.attaching());
        p.debugger.as_mut().unwrap().debugger().toggle_breakpoint(&main_c, line);
        let at = |p: &mut Panes| {
            let d = p.debugger.as_mut().unwrap().debugger();
            (d.state == State::Stopped && !d.busy()).then(|| d.location.clone()).flatten()
        };
        // It may have passed main before the breakpoint was set: run it again.
        s.end();
        let port = p.debugger_restart(&elf);
        let mut s = start(&elf, port);
        p.xcp_restart(&s.bus, &elf, Some(&from.with_extension("a2l")));
        until(&mut p, &s, "breakpoint in main", |p| at(p).is_some_and(|(f, l)| f == main_c && l == line));
        let held = s.board.lock().unwrap().t;
        assert!(held < 1_000_000_000, "stopped only at {held}");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(s.board.lock().unwrap().t, held);

        // Without the breakpoint it runs, and the server answers.
        let d = p.debugger.as_mut().unwrap().debugger();
        d.toggle_breakpoint(&main_c, line);
        d.continue_();
        until(&mut p, &s, "connect", connected);
        p.debugger.as_mut().unwrap().debugger().interrupt();
        until(&mut p, &s, "interrupt", |p| p.debugger.as_mut().unwrap().debugger().state == State::Stopped);
        std::thread::sleep(Duration::from_millis(1500));
        until(&mut p, &s, "idle", |p| !p.debugger.as_mut().unwrap().debugger().busy());
        let d = p.debugger.as_mut().unwrap().debugger();
        let (pc, n) = (d.frames[0].pc, d.stop_count);
        d.step_instruction();
        until(&mut p, &s, "step", |p| {
            let d = p.debugger.as_mut().unwrap().debugger();
            d.stop_count > n && d.state == State::Stopped && !d.busy()
        });
        assert_ne!(p.debugger.as_mut().unwrap().debugger().frames[0].pc, pc);
        assert!(connected(&mut p));

        // Without the debugger the program goes on.
        p.close_debugger();
        let t = s.board.lock().unwrap().t;
        until(&mut p, &s, "go on", |_| s.board.lock().unwrap().t > t + 50_000_000);
        s.end();
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
