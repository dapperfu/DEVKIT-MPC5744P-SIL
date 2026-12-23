//! DEVKIT-MPC5744P board window. D7 follows Hello_World_FreeRTOS on the
//! e200 QEMU harness (docs/system/ppc/e200-sil.rst in the qemu tree).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

mod dbc;
mod record;
mod serve;
use record::{Recording, Sample};

/// The e200 fork's emulator. The fork builds the DEVKIT boards into the
/// e200-softmmu target only, and the installed toolchain's qemu-system-ppc
/// predates its XOSC, PLLDIG and MC_ME models. E200_QEMU overrides the path.
const QEMU_DEFAULT: &str = "/projects/qemu/qemu-powerpc-e200-eabi/build/qemu-system-e200";

fn qemu_path() -> PathBuf {
    std::env::var_os("E200_QEMU").map_or_else(|| PathBuf::from(QEMU_DEFAULT), PathBuf::from)
}
const BOARD_JPEG: &[u8] = include_bytes!("../assets/devkit-mpc5744p.jpg");

/// Center of D7 on the photograph, as a fraction of the image width and height.
/// The RGB LED sits on the right half of the board, between the potentiometer
/// and the user switches.
const D7_X: f32 = 0.884;
const D7_Y: f32 = 0.501;

/// LEDs plugged into header J1 (Rev E), as in the Blink5 example: anode on
/// J1-04..J1-12, cathode on J1-16 (PB6). Each entry is the pad's net, the
/// pin, the pad's center on the photograph (fractions of width and height)
/// and the LED colour. J1 is the 2x8 header at the top middle; the even pins
/// run along its top row, J1-02 on the right and J1-16 on the left, 15.7 px
/// apart on the 746 px photograph, so the LEDs sit one per pad, side by side.
const J1_LEDS: [(&str, &str, f32, f32, [u8; 3]); 5] = [
    ("PA4", "J1-04", 430.3 / 746.0, 41.0 / 405.0, [220, 30, 30]),
    ("PA5", "J1-06", 414.6 / 746.0, 41.0 / 405.0, [255, 140, 0]),
    ("PA6", "J1-08", 398.9 / 746.0, 41.0 / 405.0, [240, 210, 0]),
    ("PA7", "J1-10", 383.2 / 746.0, 41.0 / 405.0, [30, 200, 50]),
    ("PA8", "J1-12", 367.5 / 746.0, 41.0 / 405.0, [40, 90, 230]),
];
/// The common return of the J1 LEDs, J1-16.
const J1_RETURN: &str = "PB6";

/// Lines the CAN window keeps before it drops the oldest.
const CAN_LINES: usize = 5000;

/// Where the board's CAN bus is bridged on the host, through QEMU's
/// `can-host-socketcan` backend. `candump <iface>` then sees the frames, and an
/// XCP master on the same interface can calibrate the target.
#[derive(Clone, PartialEq, Eq, Debug)]
enum CanBind {
    Off,
    /// can0 if a real adapter is present, otherwise vcan0.
    Auto,
    Iface(String),
}

impl CanBind {
    fn parse(arg: &str) -> Self {
        match arg {
            "off" | "none" => CanBind::Off,
            "auto" => CanBind::Auto,
            iface => CanBind::Iface(iface.to_string()),
        }
    }

    /// The `--can` value that selects this binding.
    fn arg(&self) -> String {
        match self {
            CanBind::Off => "off".into(),
            CanBind::Auto => "auto".into(),
            CanBind::Iface(n) => n.clone(),
        }
    }

    /// The host interface to open, or why there is none.
    fn resolve(&self) -> Result<Option<String>, String> {
        match self {
            CanBind::Off => Ok(None),
            CanBind::Iface(name) if iface_exists(name) => Ok(Some(name.clone())),
            CanBind::Iface(name) => Err(missing_iface(name)),
            CanBind::Auto => ["can0", "vcan0"]
                .into_iter()
                .find(|n| iface_exists(n))
                .map(|n| Some(n.to_string()))
                .ok_or_else(|| missing_iface("vcan0")),
        }
    }
}

fn iface_exists(name: &str) -> bool {
    Path::new("/sys/class/net").join(name).exists()
}

fn missing_iface(name: &str) -> String {
    format!(
        "CAN interface {name} does not exist; create it with: \
         sudo modprobe vcan && sudo ip link add dev {name} type vcan && sudo ip link set up {name}"
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Channel {
    Red,
    Green,
    Blue,
}

#[derive(Default)]
struct Board {
    red: bool,
    green: bool,
    blue: bool,
    /// J1 LED pads high, in J1_LEDS order, and PB6 driven low.
    j1: [bool; 5],
    j1_return_low: bool,
    status: String,
    /// Virtual time of the last SYNC, in ns.
    t: u64,
    /// CAN frames in the `candump -ta` display format.
    can: Vec<String>,
    /// Frames not yet handed to the DBC decoder.
    frames: Vec<dbc::Frame>,
    /// Inputs as last driven, for the recorder.
    sw: [bool; 2],
    rv1: u16,
    /// Samples taken at each SYNC while recording.
    rec: Option<Recording>,
}

/// Run control for one QEMU session, shared by the window and the harness thread.
struct Ctrl {
    state: Mutex<CtrlState>,
    cv: Condvar,
    child: Mutex<Option<Child>>,
    /// The sil socket and the next harness `seq`, once HELLO has gone out.
    sil: Mutex<Option<(UnixStream, i64)>>,
}

struct CtrlState {
    running: bool,
    /// Quanta still to run while stopped.
    steps: u32,
    quit: bool,
}

impl Ctrl {
    fn new() -> Self {
        Self {
            state: Mutex::new(CtrlState {
                running: true,
                steps: 0,
                quit: false,
            }),
            cv: Condvar::new(),
            child: Mutex::new(None),
            sil: Mutex::new(None),
        }
    }

    /// Sends one harness message, giving it the next `seq`.
    fn send(&self, mut msg: Value) -> Result<(), String> {
        let mut sil = self.sil.lock().expect("sil lock");
        let (stream, seq) = sil.as_mut().ok_or("harness not connected")?;
        msg["v"] = json!(2);
        msg["seq"] = json!(*seq);
        *seq += 1;
        send_line(stream, &msg)
    }

    /// DRIVE on a board part: `part:SW1` 0/1, `part:RV1` 0..4095.
    fn drive(&self, id: &str, value: u32) {
        let _ = self.send(json!({"type": "DRIVE", "id": id, "value": value}));
    }

    fn update(&self, f: impl FnOnce(&mut CtrlState)) {
        f(&mut self.state.lock().expect("ctrl lock"));
        self.cv.notify_all();
    }

    fn running(&self) -> bool {
        self.state.lock().expect("ctrl lock").running
    }

    /// Ends the session: QEMU is killed, which closes the sil socket.
    fn shutdown(&self) {
        self.update(|s| s.quit = true);
        if let Some(mut child) = self.child.lock().expect("child lock").take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn quitting(&self) -> bool {
        self.state.lock().expect("ctrl lock").quit
    }

    /// Blocks at a SYNC until the machine may run one more quantum.
    /// Returns None on quit, otherwise whether it had to wait.
    fn wait_turn(&self) -> Option<bool> {
        let mut state = self.state.lock().expect("ctrl lock");
        let mut waited = false;
        loop {
            if state.quit {
                return None;
            }
            if state.running {
                return Some(waited);
            }
            if state.steps > 0 {
                state.steps -= 1;
                return Some(waited);
            }
            waited = true;
            state = self
                .cv
                .wait_timeout(state, Duration::from_millis(100))
                .expect("ctrl lock")
                .0;
        }
    }
}

struct Sim {
    _dir: tempfile_dir::Dir,
}

mod tempfile_dir {
    use std::fs;
    use std::path::PathBuf;

    pub struct Dir(pub PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

const USAGE: &str = "usage: devkit-mpc5744p-sil [ELF...] [--can auto|off|IFACE] [--record FILE.mf4|FILE.h5] [--serve ADDR] [--gdb PORT] [--no-start]";

fn main() -> eframe::Result {
    let mut elfs: Vec<PathBuf> = Vec::new();
    let mut can = CanBind::Auto;
    let mut record: Option<PathBuf> = None;
    let mut serve_addr: Option<String> = None;
    let mut gdb: Option<u16> = None;
    let mut autostart = true;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--can" => match args.next() {
                Some(v) => can = CanBind::parse(&v),
                None => {
                    eprintln!("{USAGE}");
                    std::process::exit(2);
                }
            },
            "--record" => match args.next() {
                Some(v) => record = Some(PathBuf::from(v)),
                None => {
                    eprintln!("{USAGE}");
                    std::process::exit(2);
                }
            },
            "--gdb" => match args.next().and_then(|v| v.parse().ok()) {
                Some(p) => gdb = Some(p),
                None => {
                    eprintln!("--gdb needs a TCP port\n{USAGE}");
                    std::process::exit(2);
                }
            },
            "--no-start" => autostart = false,
            "--serve" => match args.next() {
                Some(v) => serve_addr = Some(v),
                None => {
                    eprintln!("{USAGE}");
                    std::process::exit(2);
                }
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if arg.starts_with('-') => {
                eprintln!("unknown option {arg}\n{USAGE}");
                std::process::exit(2);
            }
            _ => elfs.push(PathBuf::from(arg)),
        }
    }
    if elfs.is_empty() {
        elfs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("Hello_World_FreeRTOS/Hello_World_FreeRTOS.elf"));
    }
    if elfs.len() > 1 && serve_addr.is_some() {
        eprintln!("--serve takes one ELF; run one bridge per ELF on its own address");
        std::process::exit(2);
    }
    // One board per ELF: each extra ELF runs as its own process (own window,
    // own QEMU) on the same CAN binding; recordings get the ELF name appended.
    let mut children = Vec::new();
    if elfs.len() > 1 {
        let exe = std::env::current_exe().expect("current exe");
        for (k, extra) in elfs[1..].iter().enumerate() {
            let mut cmd = std::process::Command::new(&exe);
            cmd.arg(extra).arg("--can").arg(can.arg());
            // Each board's gdbstub gets the next port.
            if let Some(p) = gdb {
                cmd.arg("--gdb").arg((p + 1 + k as u16).to_string());
            }
            if !autostart {
                cmd.arg("--no-start");
            }
            if let Some(r) = &record {
                cmd.arg("--record").arg(record_for(r, extra));
            }
            match cmd.spawn() {
                Ok(c) => children.push(c),
                Err(e) => eprintln!("{}: {e}", extra.display()),
            }
        }
        record = record.map(|r| record_for(&r, &elfs[0]));
    }
    let elf = elfs.remove(0);
    let peers = elfs;
    if let Some(addr) = serve_addr {
        if let Err(e) = serve::serve(&addr, elf, can) {
            eprintln!("--serve {addr}: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1100.0, 720.0]),
        ..Default::default()
    };
    let title = format!("DEVKIT-MPC5744P - {}", elf.file_stem().unwrap_or_default().to_string_lossy());
    let result = eframe::run_native(
        &title,
        native,
        Box::new(|cc| Ok(Box::new(View::new(cc, elf, can, record, peers, gdb, autostart)))),
    );
    for mut c in children {
        let _ = c.wait();
    }
    result
}

/// run.mf4 + ECM1.elf -> run_ECM1.mf4
fn record_for(path: &Path, elf: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let tag = elf.file_stem().unwrap_or_default().to_string_lossy();
    let mut name = format!("{stem}_{tag}");
    if let Some(ext) = path.extension() {
        name = format!("{name}.{}", ext.to_string_lossy());
    }
    path.with_file_name(name)
}

struct Session {
    board: Arc<Mutex<Board>>,
    ctrl: Arc<Ctrl>,
}

impl Session {
    fn start(elf: PathBuf, can: CanBind, gdb: Option<u16>) -> Self {
        let board = Arc::new(Mutex::new(Board {
            status: format!("starting QEMU with {}", elf.display()),
            ..Default::default()
        }));
        let ctrl = Arc::new(Ctrl::new());
        let (b, c) = (Arc::clone(&board), Arc::clone(&ctrl));
        thread::spawn(move || run_qemu(b, c, elf, can, gdb));
        Self { board, ctrl }
    }

    /// A session with no QEMU behind it, for a window opened with QEMU stopped.
    fn stopped() -> Self {
        let ctrl = Arc::new(Ctrl::new());
        ctrl.update(|s| s.quit = true);
        let board = Arc::new(Mutex::new(Board {
            status: "QEMU stopped".into(),
            ..Default::default()
        }));
        Self { board, ctrl }
    }
}

struct View {
    session: Session,
    pot: u32,
    sent_pot: Option<u32>,
    switches: [bool; 2],
    elf: PathBuf,
    can_bind: CanBind,
    /// Text of the custom interface field in Settings.
    can_custom: String,
    texture: egui::TextureHandle,
    show_can: bool,
    /// The CAN view floats in its own window instead of sitting under the board.
    can_popped: bool,
    /// The loaded DBC; the CAN view shows its signals in a table.
    decoder: Option<dbc::Decoder>,
    /// Show the scrolling dump even with a DBC loaded.
    can_raw: bool,
    /// Highlight changed values in amber for a second.
    can_diff: bool,
    /// `--record`: recording starts with each session and is saved here on exit.
    record_to: Option<PathBuf>,
    /// The other ELFs started with this one (their boards run in child processes).
    peers: Vec<PathBuf>,
    /// QEMU is started with its gdbstub on `gdb_port`.
    gdb: bool,
    gdb_port: u16,
}

impl View {
    /// The .a2l files next to this window's ELF and its peers, in order.
    fn a2l_files(&self) -> Vec<PathBuf> {
        std::iter::once(&self.elf)
            .chain(&self.peers)
            .map(|e| e.with_extension("a2l"))
            .filter(|a| a.is_file())
            .collect()
    }

    /// Start xcp-client with one server connection per A2L.
    fn launch_xcp(&self, a2ls: &[PathBuf]) {
        let exe = std::env::var("XCP_CLIENT").unwrap_or_else(|_| "xcp-client".into());
        let mut cmd = std::process::Command::new(&exe);
        for a in a2ls {
            cmd.arg("--a2l").arg(a);
        }
        if let Err(e) = cmd.spawn() {
            self.session.board.lock().expect("board lock").status = format!("{exe}: {e}");
        }
    }

    fn load(&mut self, elf: PathBuf) {
        self.session.ctrl.shutdown();
        self.elf = elf.clone();
        self.save_cli_recording();
        self.session = Session::start(elf, self.can_bind.clone(), self.gdb.then_some(self.gdb_port));
        self.sent_pot = None;
        self.switches = [false; 2];
        if self.record_to.is_some() {
            self.start_recording();
        }
    }

    fn stop_qemu(&mut self) {
        self.session.ctrl.shutdown();
        self.save_cli_recording();
        set_status(&self.session.board, "QEMU stopped");
    }

    fn start_recording(&self) {
        let mut board = self.session.board.lock().expect("board lock");
        board.rec = Some(Recording::new(self.elf.display().to_string()));
        board.status = "recording".into();
    }

    /// Stops recording and returns what was recorded.
    fn take_recording(&self) -> Option<Recording> {
        self.session.board.lock().expect("board lock").rec.take()
    }

    fn save_recording(&self, rec: &Recording, path: &Path) {
        let status = match rec.save(path) {
            Ok(()) => format!("saved {} samples to {}", rec.samples.len(), path.display()),
            Err(e) => format!("could not save recording: {e}"),
        };
        eprintln!("{status}");
        set_status(&self.session.board, status);
    }

    fn save_cli_recording(&self) {
        if let (Some(path), Some(rec)) = (&self.record_to, self.take_recording()) {
            self.save_recording(&rec, path);
        }
    }

    /// Stops the recording and asks where to save it.
    fn save_recording_as(&self) {
        let Some(rec) = self.take_recording() else {
            return;
        };
        let stem = self
            .elf
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "recording".into());
        let path = rfd::FileDialog::new()
            .set_title("Save recording")
            .set_file_name(format!("{stem}.mf4"))
            .add_filter("MDF4", &["mf4"])
            .add_filter("HDF5", &["h5", "hdf5"])
            .save_file();
        match path {
            Some(path) => self.save_recording(&rec, &path),
            // Cancelled: keep the samples so they can be saved later.
            None => self.session.board.lock().expect("board lock").rec = Some(rec),
        }
    }

    fn recording(&self) -> Option<usize> {
        let board = self.session.board.lock().expect("board lock");
        board.rec.as_ref().map(|r| r.samples.len())
    }

    /// RV1 and the user switches SW1/SW2, driven through the harness.
    fn input_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("inputs").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("RV1");
                ui.add(egui::Slider::new(&mut self.pot, 0..=4095).text("travel"));
                ui.separator();
                for (i, pressed) in self.switches.iter_mut().enumerate() {
                    let mut now = *pressed;
                    ui.toggle_value(&mut now, format!("SW{}", i + 1))
                        .on_hover_text("Click to press and hold; click again to release");
                    if now != *pressed {
                        *pressed = now;
                        self.session.board.lock().expect("board lock").sw[i] = now;
                        self.session
                            .ctrl
                            .drive(&format!("part:SW{}", i + 1), u32::from(now));
                    }
                }
            });
        });
        let connected = self.session.ctrl.sil.lock().expect("sil lock").is_some();
        if connected && self.sent_pot != Some(self.pot) {
            self.session.ctrl.drive("part:RV1", self.pot);
            self.session.board.lock().expect("board lock").rv1 = self.pot as u16;
            self.sent_pot = Some(self.pot);
        }
    }

    fn menu_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("menu").show(ctx, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("File", |ui| {
                    if ui.button("Load ELF…").clicked() {
                        ui.close();
                        let start = self.elf.parent().map(Path::to_path_buf);
                        let mut dialog = rfd::FileDialog::new()
                            .set_title("Load ELF")
                            .add_filter("ELF", &["elf"])
                            .add_filter("All files", &["*"]);
                        if let Some(dir) = start {
                            dialog = dialog.set_directory(dir);
                        }
                        if let Some(path) = dialog.pick_file() {
                            self.load(path);
                        }
                    }
                    if ui.button("Reload").clicked() {
                        ui.close();
                        self.load(self.elf.clone());
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Simulation", |ui| {
                    let running = self.session.ctrl.running();
                    if ui.add_enabled(!running, egui::Button::new("Run")).clicked() {
                        self.run();
                        ui.close();
                    }
                    if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
                        self.stop();
                        ui.close();
                    }
                    if ui
                        .add_enabled(!running, egui::Button::new("Step"))
                        .clicked()
                    {
                        self.step();
                        ui.close();
                    }
                    let a2ls = self.a2l_files();
                    if !a2ls.is_empty() {
                        ui.separator();
                        let label = format!("Launch XCP client ({} A2L)", a2ls.len());
                        if ui.button(label).on_hover_text(
                            a2ls.iter().map(|a| a.display().to_string()).collect::<Vec<_>>().join("\n"),
                        ).clicked() {
                            self.launch_xcp(&a2ls);
                            ui.close();
                        }
                    }
                });
                ui.menu_button("Record", |ui| {
                    let rec = self.recording();
                    if ui
                        .add_enabled(rec.is_none(), egui::Button::new("Start recording"))
                        .on_hover_text("Sample D7, SW1, SW2 and RV1 at every 1 ms SYNC")
                        .clicked()
                    {
                        self.start_recording();
                        ui.close();
                    }
                    if ui
                        .add_enabled(rec.is_some(), egui::Button::new("Stop and save…"))
                        .on_hover_text("Save as .mf4 (MDF4) or .h5 (HDF5)")
                        .clicked()
                    {
                        ui.close();
                        self.save_recording_as();
                    }
                    if ui
                        .add_enabled(rec.is_some(), egui::Button::new("Discard"))
                        .clicked()
                    {
                        self.take_recording();
                        ui.close();
                    }
                });
                ui.menu_button("Settings", |ui| {
                    ui.label("CAN bus on the host (socketcan)");
                    let before = self.can_bind.clone();
                    let mut bind = before.clone();
                    ui.radio_value(&mut bind, CanBind::Auto, "Auto: can0 if present, else vcan0");
                    ui.radio_value(&mut bind, CanBind::Iface("vcan0".into()), "vcan0");
                    ui.radio_value(&mut bind, CanBind::Iface("can0".into()), "can0");
                    ui.horizontal(|ui| {
                        let custom = CanBind::Iface(self.can_custom.clone());
                        ui.radio_value(&mut bind, custom, "Other:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.can_custom).desired_width(80.0),
                        );
                    });
                    ui.radio_value(&mut bind, CanBind::Off, "Off (log only)");
                    match before.resolve() {
                        Ok(Some(i)) => ui.weak(format!("bound to {i}")),
                        Ok(None) => ui.weak("not bound"),
                        Err(_) => ui.weak("interface missing"),
                    };
                    if bind != before {
                        self.can_bind = bind;
                        ui.close();
                        self.load(self.elf.clone());
                    }
                });
                ui.menu_button("View", |ui| {
                    ui.checkbox(&mut self.show_can, "CAN traffic");
                    ui.add_enabled(
                        self.show_can,
                        egui::Checkbox::new(&mut self.can_popped, "Pop out CAN traffic"),
                    );
                });
            });
        });
    }

    fn tool_bar(&mut self, ctx: &egui::Context, t: u64) {
        egui::TopBottomPanel::top("tools").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let running = self.session.ctrl.running();
                if ui
                    .add_enabled(!running, egui::Button::new("▶ Run"))
                    .clicked()
                {
                    self.run();
                }
                if ui
                    .add_enabled(running, egui::Button::new("⏹ Stop"))
                    .clicked()
                {
                    self.stop();
                }
                if ui
                    .add_enabled(!running, egui::Button::new("⏭ Step"))
                    .on_hover_text("Run one 1 ms lockstep quantum")
                    .clicked()
                {
                    self.step();
                }
                ui.separator();
                let alive = !self.session.ctrl.quitting();
                if alive {
                    if ui.button("⏏ Stop QEMU").on_hover_text("Kill QEMU").clicked() {
                        self.stop_qemu();
                    }
                } else if ui.button("⏻ Start QEMU").on_hover_text("Start QEMU with the loaded ELF").clicked() {
                    self.load(self.elf.clone());
                }
                let gdb_toggled = ui
                    .checkbox(&mut self.gdb, "GDB server")
                    .on_hover_text(format!("Start QEMU with its gdbstub: target remote :{}", self.gdb_port))
                    .changed();
                ui.add_enabled(
                    !self.gdb,
                    egui::DragValue::new(&mut self.gdb_port).range(1024..=65535),
                );
                // The gdbstub is a QEMU option: a running QEMU restarts to take it.
                if gdb_toggled && alive {
                    self.load(self.elf.clone());
                }
                ui.separator();
                ui.monospace(format!("t = {:.3} ms", t as f64 / 1e6));
                ui.separator();
                let name = self
                    .elf
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.label(name);
                ui.separator();
                if let Some(n) = self.recording() {
                    ui.colored_label(egui::Color32::from_rgb(220, 40, 40), format!("● REC {n}"));
                    ui.separator();
                }
                match self.can_bind.resolve() {
                    Ok(Some(i)) => ui.label(format!("CAN ⇄ {i}")),
                    Ok(None) => ui.weak("CAN not bound"),
                    Err(e) => ui
                        .colored_label(ui.visuals().warn_fg_color, "CAN interface missing")
                        .on_hover_text(e),
                };
            });
        });
    }

    fn run(&self) {
        self.session.ctrl.update(|s| s.running = true);
    }

    fn stop(&self) {
        self.session.ctrl.update(|s| {
            s.running = false;
            s.steps = 0;
        });
    }

    fn step(&self) {
        self.session.ctrl.update(|s| s.steps += 1);
    }

    /// The floating CAN window, when it is popped out.
    fn can_window(&mut self, ctx: &egui::Context) {
        if !self.show_can || !self.can_popped {
            return;
        }
        let mut open = true;
        egui::Window::new("CAN traffic")
            .open(&mut open)
            .default_size([560.0, 320.0])
            .show(ctx, |ui| self.can_contents(ui));
        self.show_can = open;
    }

    /// Frame count, Clear, Dock/Pop out, and the frames in `candump -ta` form.
    fn can_contents(&mut self, ui: &mut egui::Ui) {
        let mut board = self.session.board.lock().expect("board lock");
        ui.horizontal(|ui| {
            if !self.can_popped {
                ui.strong("CAN traffic");
            }
            ui.label(format!("{} frames", board.can.len()));
            if ui.button("Clear").clicked() {
                board.can.clear();
            }
            let label = if self.can_popped { "Dock" } else { "Pop out" };
            if ui.button(label).clicked() {
                self.can_popped = !self.can_popped;
            }
            ui.separator();
            if ui.button("Load DBC…").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("CAN database", &["dbc", "DBC"])
                    .pick_file()
                {
                    match std::fs::read(&path)
                        .map_err(|e| e.to_string())
                        .and_then(|b| dbc::Dbc::parse(&String::from_utf8_lossy(&b)))
                    {
                        Ok(d) => {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            self.decoder = Some(dbc::Decoder::new(d, name.into_owned()));
                        }
                        Err(e) => board.status = format!("DBC {}: {e}", path.display()),
                    }
                }
            }
            if let Some(d) = &self.decoder {
                ui.weak(&d.name);
                if ui.small_button("✕").on_hover_text("Unload the DBC").clicked() {
                    self.decoder = None;
                }
            }
            if self.decoder.is_some() {
                ui.checkbox(&mut self.can_diff, "diff")
                    .on_hover_text("Highlight a changed value in amber for 1 s");
                ui.checkbox(&mut self.can_raw, "Raw dump");
            }
        });
        ui.separator();
        if let (Some(d), false) = (&self.decoder, self.can_raw) {
            drop(board);
            signal_table(ui, d, self.can_diff);
            return;
        }
        let row = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::both()
            .id_salt("can")
            .stick_to_bottom(true)
            .auto_shrink(false)
            .show_rows(ui, row, board.can.len(), |ui, range| {
                for line in &board.can[range] {
                    ui.monospace(line);
                }
            });
    }

    fn new(
        cc: &eframe::CreationContext<'_>,
        elf: PathBuf,
        can: CanBind,
        record_to: Option<PathBuf>,
        peers: Vec<PathBuf>,
        gdb: Option<u16>,
        autostart: bool,
    ) -> Self {
        let image = image::load_from_memory(BOARD_JPEG).expect("board jpeg");
        let rgba = image.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        let texture =
            cc.egui_ctx
                .load_texture("devkit-mpc5744p", color, egui::TextureOptions::LINEAR);
        let view = Self {
            session: if autostart {
                Session::start(elf.clone(), can.clone(), gdb)
            } else {
                Session::stopped()
            },
            elf,
            can_custom: match &can {
                CanBind::Iface(i) => i.clone(),
                _ => "slcan0".into(),
            },
            can_bind: can,
            texture,
            show_can: true,
            can_popped: false,
            decoder: None,
            can_raw: false,
            can_diff: false,
            pot: 2048,
            sent_pot: None,
            switches: [false; 2],
            record_to,
            peers,
            gdb: gdb.is_some(),
            gdb_port: gdb.unwrap_or(1234),
        };
        if autostart && view.record_to.is_some() {
            view.start_recording();
        }
        view
    }
}

impl eframe::App for View {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint();
        let board = self
            .session
            .board
            .lock()
            .expect("board lock")
            .clone_lights();
        self.menu_bar(ctx);
        self.tool_bar(ctx, board.t);
        self.input_bar(ctx);
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.label(&board.status);
        });
        let frames = std::mem::take(&mut self.session.board.lock().expect("board lock").frames);
        if let Some(d) = &mut self.decoder {
            frames.iter().for_each(|f| d.feed(f));
        }
        self.can_window(ctx);
        if self.show_can && !self.can_popped {
            // Docked under the board; drag the top edge to resize it.
            egui::TopBottomPanel::bottom("can")
                .resizable(true)
                .default_height(220.0)
                .min_height(80.0)
                .max_height(ctx.content_rect().height() * 0.8)
                .show(ctx, |ui| self.can_contents(ui));
        }
        egui::CentralPanel::default().show(ctx, |ui| {
            let available = ui.available_size();
            let image_size = self.texture.size_vec2();
            let scale = (available.x / image_size.x).min(available.y / image_size.y);
            let size = image_size * scale;
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            ui.painter().image(
                self.texture.id(),
                rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
            let center = rect.min + rect.size() * egui::vec2(D7_X, D7_Y);
            let radius = (rect.width().min(rect.height()) * 0.012).max(6.0);
            paint_channel(
                ui,
                center + egui::vec2(-radius * 0.7, 0.0),
                radius,
                board.red,
                egui::Color32::from_rgb(220, 30, 30),
            );
            paint_channel(
                ui,
                center,
                radius,
                board.green,
                egui::Color32::from_rgb(30, 200, 50),
            );
            paint_channel(
                ui,
                center + egui::vec2(radius * 0.7, 0.0),
                radius,
                board.blue,
                egui::Color32::from_rgb(40, 80, 230),
            );
            // One LED per J1 pad, a little under half the pin pitch wide so
            // neighbours never overlap. Lit when its pad is high and PB6 low.
            let pitch = rect.width() * 15.7 / 746.0;
            for (i, (_, _, x, y, c)) in J1_LEDS.iter().enumerate() {
                let center = rect.min + rect.size() * egui::vec2(*x, *y);
                let on = board.j1[i] && board.j1_return_low;
                ui.painter().circle_stroke(
                    center,
                    pitch * 0.45,
                    egui::Stroke::new(1.0, egui::Color32::WHITE),
                );
                paint_channel(
                    ui,
                    center,
                    pitch * 0.42,
                    on,
                    egui::Color32::from_rgb(c[0], c[1], c[2]),
                );
                if on {
                    ui.painter().circle_filled(
                        center,
                        pitch * 0.7,
                        egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], 60),
                    );
                }
            }
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.session.ctrl.shutdown();
        self.save_cli_recording();
    }
}

impl Board {
    fn clone_lights(&self) -> Board {
        Board {
            red: self.red,
            green: self.green,
            blue: self.blue,
            j1: self.j1,
            j1_return_low: self.j1_return_low,
            status: self.status.clone(),
            t: self.t,
            ..Default::default()
        }
    }
}

/// Message, signal, rate and value for every signal in the DBC, one row each,
/// updated in place.
fn signal_table(ui: &mut egui::Ui, d: &dbc::Decoder, diff: bool) {
    use egui_extras::{Column, TableBuilder};
    let amber = egui::Color32::from_rgb(255, 176, 0);
    let row_h = ui.text_style_height(&egui::TextStyle::Monospace) + 4.0;
    let rows: Vec<(&dbc::Message, &dbc::Signal)> = d
        .dbc
        .messages
        .values()
        .flat_map(|m| m.signals.iter().map(move |s| (m, s)))
        .collect();
    TableBuilder::new(ui)
        .id_salt("can-signals")
        .striped(true)
        .resizable(true)
        .auto_shrink(false)
        .column(Column::auto().at_least(140.0))
        .column(Column::auto().at_least(160.0))
        .column(Column::auto().at_least(80.0))
        .column(Column::remainder())
        .header(row_h, |mut h| {
            for t in ["Message", "Signal", "Rate", "Value"] {
                h.col(|ui| {
                    ui.strong(t);
                });
            }
        })
        .body(|body| {
            body.rows(row_h, rows.len(), |mut row| {
                let (m, s) = rows[row.index()];
                let st = d.state.get(&m.id);
                let id = m.id & !dbc::EXT_FLAG;
                row.col(|ui| {
                    ui.monospace(format!("{id:03X} {}", m.name));
                });
                row.col(|ui| {
                    ui.monospace(&s.name);
                });
                row.col(|ui| {
                    let rate = st.and_then(|st| st.rate());
                    ui.monospace(rate.map_or("—".into(), |r| format!("{r:.1} Hz")));
                });
                row.col(|ui| match st.and_then(|st| st.last.get(&s.name)) {
                    Some((v, changed)) => {
                        let mut text = egui::RichText::new(v).monospace();
                        if diff && changed.elapsed() < Duration::from_secs(1) {
                            text = text.background_color(amber).color(egui::Color32::BLACK);
                        }
                        ui.label(text);
                    }
                    None => {
                        ui.weak("—");
                    }
                });
            });
        });
}

fn paint_channel(ui: &egui::Ui, center: egui::Pos2, radius: f32, on: bool, color: egui::Color32) {
    let color = if on {
        color
    } else {
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40)
    };
    ui.painter().circle_filled(center, radius, color);
}

fn run_qemu(board: Arc<Mutex<Board>>, ctrl: Arc<Ctrl>, elf: PathBuf, can: CanBind, gdb: Option<u16>) {
    let result = run_qemu_inner(&board, &ctrl, &elf, &can, gdb);
    if !ctrl.quitting() {
        match result {
            Err(err) => set_status(&board, err),
            Ok(()) => set_status(&board, "QEMU exited"),
        }
    }
    ctrl.shutdown();
}

fn run_qemu_inner(
    board: &Arc<Mutex<Board>>,
    ctrl: &Ctrl,
    elf: &Path,
    can: &CanBind,
    gdb: Option<u16>,
) -> Result<(), String> {
    let qemu = qemu_path();
    if !qemu.is_file() {
        return Err(format!("QEMU is not at {} (set E200_QEMU)", qemu.display()));
    }
    if !elf.is_file() {
        return Err(format!("ELF is not at {}", elf.display()));
    }
    static SESSION: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devkit-sil-{}-{}",
        std::process::id(),
        SESSION.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let sil_path = dir.join("sil.sock");
    let qmp_path = dir.join("qmp.sock");
    let can_path = dir.join("can0.log");
    // A missing interface is reported but does not stop the simulation.
    let (host_if, can_note) = match can.resolve() {
        Ok(Some(i)) => (Some(i.clone()), format!("CAN bridged to {i}")),
        Ok(None) => (None, String::new()),
        Err(e) => (None, e),
    };
    let mut cmd = Command::new(&qemu);
    cmd.args(["-object", "can-bus,id=canbus0"]);
    // The host backends must come after the bus they link to.
    if let Some(i) = &host_if {
        cmd.args([
            "-object",
            &format!("can-host-socketcan,id=canhost0,if={i},canbus=canbus0"),
        ]);
    }
    if let Some(port) = gdb {
        cmd.args(["-gdb", &format!("tcp::{port}")]);
    }
    let mut child = cmd
        .args([
            "-display",
            "none",
            "-M",
            "devkit-mpc5744p,sil=sil,sil-strict=on,canbus0=canbus0",
            "-object",
            &format!(
                "can-host-candump,id=canlog0,file={},if=can0,canbus=canbus0",
                can_path.display()
            ),
            "-chardev",
            &format!(
                "socket,id=sil,path={},server=on,wait=off",
                sil_path.display()
            ),
            "-qmp",
            &format!("unix:{},server=on,wait=off", qmp_path.display()),
            "-icount",
            "shift=4,sleep=off",
            "-kernel",
        ])
        .arg(elf)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", qemu.display()))?;

    let stderr = child.stderr.take();
    let qemu_log = Arc::new(Mutex::new(String::new()));
    let err_board = Arc::clone(board);
    let err_log = Arc::clone(&qemu_log);
    if let Some(stderr) = stderr {
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if !line.is_empty() {
                    *err_log.lock().expect("qemu log") = line.clone();
                    set_status(&err_board, line);
                }
            }
        });
    }

    *ctrl.child.lock().expect("child lock") = Some(child);
    if !can_note.is_empty() {
        set_status(board, can_note);
    }
    if ctrl.quitting() {
        return Ok(());
    }
    let _held = Sim {
        _dir: tempfile_dir::Dir(dir),
    };
    let can_board = Arc::clone(board);
    thread::spawn(move || tail_can(&can_path, &can_board));

    let qmp = connect_unix(&qmp_path).map_err(|err| qemu_failure(ctrl, &qemu_log, err))?;
    let hash = map_hash(qmp)?;
    let sil = connect_unix(&sil_path)?;
    let reader = BufReader::new(sil.try_clone().map_err(|e| e.to_string())?);
    *ctrl.sil.lock().expect("sil lock") = Some((sil, 0));
    let hello = |count: Vec<String>| {
        ctrl.send(json!({
            "type": "HELLO",
            "version": 2,
            "board": "DEVKIT-MPC5744P",
            "rev": "E1",
            "soc": "MPC5744P",
            "map_hash": hash,
            "mode": "lockstep",
            "quantum_ns": 1_000_000,
            "observe": "events",
            "count": count
        }))
    };
    // Pad nets are counted, one COUNT per quantum, instead of one OBSERVE
    // per edge: a 100 kHz PWM pad is 200,000 OBSERVE messages a second and
    // the window reads only the led: events. READY names the pad nets, so
    // the first HELLO counts nothing and the second counts every pad net.
    let mut lines = reader.lines();
    // Each HELLO answers READY and then SYNCs afresh, so everything up to
    // the second READY, the first session's SYNC among it, is dropped.
    let mut until_ready = || -> Result<Value, String> {
        loop {
            let line = lines
                .next()
                .ok_or("harness closed before READY")?
                .map_err(|e| e.to_string())?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match msg.get("type").and_then(Value::as_str) {
                Some("READY") => return Ok(msg),
                Some("ERROR") => return Err(format!("HELLO: {line}")),
                _ => {}
            }
        }
    };
    hello(Vec::new())?;
    let ready = until_ready()?;
    // The J1 LED pads and their return are observed, not counted: they
    // change at most 64 times a second.
    hello(
        pad_nets(&ready)
            .into_iter()
            .filter(|n| n != J1_RETURN && !J1_LEDS.iter().any(|l| l.0 == n))
            .collect(),
    )?;
    until_ready()?;
    set_status(board, "harness ready");

    let mut origin: Option<(u64, Instant)> = None;
    for line in lines {
        let line = line.map_err(|e| e.to_string())?;
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        match msg.get("type").and_then(Value::as_str) {
            Some("OBSERVE") => {
                if let Some((channel, on)) = led_from_observe(&msg) {
                    let mut board = board.lock().expect("board lock");
                    match channel {
                        Channel::Red => board.red = on,
                        Channel::Green => board.green = on,
                        Channel::Blue => board.blue = on,
                    }
                    board.status = "Hello_World_FreeRTOS".to_string();
                } else if let Some((net, high)) = net_from_observe(&msg) {
                    let mut board = board.lock().expect("board lock");
                    if net == J1_RETURN {
                        board.j1_return_low = !high;
                    } else if let Some(i) = J1_LEDS.iter().position(|l| l.0 == net) {
                        board.j1[i] = high;
                    }
                }
            }
            Some("SYNC") => {
                let t = msg.get("t").and_then(Value::as_u64).unwrap_or(0);
                {
                    let mut b = board.lock().expect("board lock");
                    b.t = t;
                    let sample = Sample {
                        t,
                        red: b.red,
                        green: b.green,
                        blue: b.blue,
                        sw1: b.sw[0],
                        sw2: b.sw[1],
                        rv1: b.rv1,
                    };
                    if let Some(rec) = b.rec.as_mut() {
                        rec.samples.push(sample);
                    }
                }
                match ctrl.wait_turn() {
                    None => break,
                    // Real-time pacing starts over after a stop.
                    Some(true) => origin = Some((t, Instant::now())),
                    Some(false) => {}
                }
                let start = *origin.get_or_insert((t, Instant::now()));
                let due = start.1 + Duration::from_nanos(t.saturating_sub(start.0));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    thread::sleep(wait);
                }
                let sync_seq = msg.get("seq").and_then(Value::as_i64).unwrap_or(0);
                ctrl.send(json!({"type": "CONTINUE", "ref": sync_seq}))?;
            }
            Some("ERROR") => {
                let code = msg.get("code").and_then(Value::as_str).unwrap_or("error");
                let message = msg.get("message").and_then(Value::as_str).unwrap_or("");
                set_status(board, format!("{code} {message}"));
            }
            Some("READY") => set_status(board, "harness ready"),
            _ => {}
        }
        let exited = ctrl
            .child
            .lock()
            .expect("child lock")
            .as_mut()
            .is_none_or(|child| matches!(child.try_wait(), Ok(Some(_))));
        if exited {
            break;
        }
    }
    Ok(())
}

/// Follows the can-host-candump log and appends each frame to the board.
/// The log is closed when QEMU exits and the temporary directory goes away.
fn tail_can(path: &Path, board: &Arc<Mutex<Board>>) {
    let start = Instant::now();
    let file = loop {
        match std::fs::File::open(path) {
            Ok(f) => break f,
            Err(_) if start.elapsed() < Duration::from_secs(5) => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(_) => return,
        }
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        match reader.read_line(&mut line) {
            Ok(0) => {
                if !path.exists() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Ok(_) if line.ends_with('\n') => {
                if let Some(text) = candump_display(line.trim_end()) {
                    let mut board = board.lock().expect("board lock");
                    if board.can.len() >= CAN_LINES {
                        board.can.drain(..CAN_LINES / 10);
                    }
                    board.can.push(text);
                    if let Some(f) = dbc::parse_log_frame(line.trim_end()) {
                        if board.frames.len() >= CAN_LINES {
                            board.frames.drain(..CAN_LINES / 10);
                        }
                        board.frames.push(f);
                    }
                }
                line.clear();
            }
            Ok(_) => thread::sleep(Duration::from_millis(5)),
            Err(_) => return,
        }
    }
}

/// Turns a `candump -l` log line, `(1697535023.000000) can0 123#1122`, into
/// the line `candump -ta can0` prints, `(1697535023.000000)  can0  123   [2]  11 22`.
fn candump_display(log: &str) -> Option<String> {
    let mut parts = log.split_whitespace();
    let stamp = parts.next()?;
    let iface = parts.next()?;
    let frame = parts.next()?;
    let (id, rest) = frame.split_once('#')?;
    let id = format!("{id:>3}");
    let id = if id.len() > 3 { format!("{id:>8}") } else { id };
    if let Some(fd) = rest.strip_prefix('#') {
        let data = fd.get(1..).unwrap_or("");
        let bytes = hex_bytes(data)?;
        return Some(format!(
            "{stamp}  {iface}  {id}  [{:02}]  {}",
            bytes.len(),
            bytes.join(" ")
        ));
    }
    if let Some(dlc) = rest.strip_prefix('R') {
        let dlc = dlc.chars().next().and_then(|c| c.to_digit(16)).unwrap_or(0);
        return Some(format!("{stamp}  {iface}  {id}   [{dlc}]  remote request"));
    }
    let bytes = hex_bytes(rest)?;
    Some(format!(
        "{stamp}  {iface}  {id}   [{}]  {}",
        bytes.len(),
        bytes.join(" ")
    ))
}

fn hex_bytes(data: &str) -> Option<Vec<String>> {
    let data: String = data.chars().filter(|c| *c != '.').collect();
    if data.len() % 2 != 0 || !data.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(
        data.as_bytes()
            .chunks(2)
            .map(|c| String::from_utf8_lossy(c).to_uppercase())
            .collect(),
    )
}

fn led_from_observe(msg: &Value) -> Option<(Channel, bool)> {
    let id = msg.get("id").and_then(Value::as_str)?;
    let channel = match id {
        "led:D7-red" => Channel::Red,
        "led:D7-green" => Channel::Green,
        "led:D7-blue" => Channel::Blue,
        _ => return None,
    };
    let on = match msg.get("value").and_then(Value::as_str)? {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    Some((channel, on))
}

/// A net's level from an OBSERVE of `net:NAME`: the name and whether it is high.
fn net_from_observe(msg: &Value) -> Option<(&str, bool)> {
    let net = msg
        .get("id")
        .and_then(Value::as_str)?
        .strip_prefix("net:")?;
    let high = match msg.get("value").and_then(Value::as_str)? {
        "high" => true,
        "low" => false,
        _ => return None,
    };
    Some((net, high))
}

/// The board nets on MCU pads, from READY's `pads` list.
fn pad_nets(ready: &Value) -> Vec<String> {
    ready
        .get("pads")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("net").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn map_hash(mut qmp: UnixStream) -> Result<String, String> {
    let mut reader = BufReader::new(qmp.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    send_line(&mut qmp, &json!({"execute": "qmp_capabilities"}))?;
    line.clear();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    send_line(
        &mut qmp,
        &json!({
            "execute": "qom-get",
            "arguments": {"path": "/machine/sil-bridge", "property": "map-hash"}
        }),
    )?;
    line.clear();
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let msg: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
    msg.get("return")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("map-hash: {line}"))
}

fn send_line(stream: &mut UnixStream, value: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stream.write_all(&bytes).map_err(|e| e.to_string())
}

fn connect_unix(path: &Path) -> Result<UnixStream, String> {
    let start = Instant::now();
    let mut last = String::from("socket not ready");
    while start.elapsed() < Duration::from_secs(5) {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                last = err.to_string();
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    Err(format!("{}: {last}", path.display()))
}

fn qemu_failure(ctrl: &Ctrl, log: &Mutex<String>, err: String) -> String {
    thread::sleep(Duration::from_millis(150));
    let line = log.lock().expect("qemu log").clone();
    let dead = ctrl
        .child
        .lock()
        .expect("child lock")
        .as_mut()
        .and_then(|child| child.try_wait().ok().flatten())
        .is_some();
    if dead && !line.is_empty() {
        line
    } else {
        err
    }
}

fn set_status(board: &Arc<Mutex<Board>>, status: impl Into<String>) {
    if let Ok(mut board) = board.lock() {
        board.status = status.into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_nets_from_ready() {
        let ready = serde_json::json!({"type":"READY","pads":[
            {"pad":"PA11","net":"PA11"},{"pad":"PC12","net":"D7_RED"},{"pad":"PB0"}]});
        assert_eq!(pad_nets(&ready), vec!["PA11", "D7_RED"]);
        assert!(pad_nets(&serde_json::json!({"type":"READY"})).is_empty());
    }

    #[test]
    fn observe_on_and_off() {
        let on = serde_json::json!({"type":"OBSERVE","id":"led:D7-red","value":"on"});
        let off = serde_json::json!({"type":"OBSERVE","id":"led:D7-blue","value":"off"});
        assert_eq!(led_from_observe(&on), Some((Channel::Red, true)));
        assert_eq!(led_from_observe(&off), Some((Channel::Blue, false)));
        let net = serde_json::json!({"type":"OBSERVE","id":"net:PA0","value":"high"});
        assert_eq!(led_from_observe(&net), None);
        assert_eq!(net_from_observe(&net), Some(("PA0", true)));
        let low = serde_json::json!({"type":"OBSERVE","id":"net:PB6","value":"low"});
        assert_eq!(net_from_observe(&low), Some(("PB6", false)));
        let float = serde_json::json!({"type":"OBSERVE","id":"net:PE7","value":"float"});
        assert_eq!(net_from_observe(&float), None);
    }

    #[test]
    fn candump_lines() {
        assert_eq!(
            candump_display("(1697535023.000000) can0 123#1122334455667788").as_deref(),
            Some("(1697535023.000000)  can0  123   [8]  11 22 33 44 55 66 77 88")
        );
        assert_eq!(
            candump_display("(1.000000) can0 12345678#").as_deref(),
            Some("(1.000000)  can0  12345678   [0]  ")
        );
        assert_eq!(
            candump_display("(1.000000) can0 7FF#R").as_deref(),
            Some("(1.000000)  can0  7FF   [0]  remote request")
        );
        assert_eq!(
            candump_display("(1.000000) can0 100##1aabb").as_deref(),
            Some("(1.000000)  can0  100  [02]  AA BB")
        );
    }
}
